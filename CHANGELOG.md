# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.20.0] - 2026-12-31

### Added

- **Syncs: know when everything announced before a point is in the tiles.** Send `{"sync": "<token>"}` on a channel (`SELECT pg_notify('tile_update', '{"sync": "deploy-42"}')`; the token is 1 to 128 ASCII letters, digits, `-`, `_`, `.` or `:`). Every source on that channel reaches it once each notification it heard before it is drawn into its tiles or given up on: it waits behind a failed batch's retries and a catch-up after a lost connection, and a `memory` source applies the low zooms it holds back at once for it. The source's status (`status` in the admin API's source views, `GET /status`) shows it as `last_sync`: `token`, `at`, and `complete`, which is `true` when nothing is known to be missing from what this process applied since it opened the tiles (no update given up on, no tile that failed to render, no catch-up after a lost connection, no watched-file regeneration swapped in while updates kept landing). Since PostgreSQL delivers notifications in commit order, a sync reached with `complete: true` means every change committed before it that this process heard is in the tiles: with a file that was complete when the process started listening, that's what a process needs to hand it over at a restart. A payload with a `layer` stays an update even if it has a `sync` key. A sync doesn't count in `pending_updates` or move `last_change_at`; `tilefeed_notifications_total{result="sync"}` counts them. See [Syncs](docs/configuration.md#syncs).

### Changed

- **Dependencies:** `chacha20` 0.10.1 and `pin-project-lite` 0.2.17, both yanked, are replaced by 0.10.2 and 0.2.19.
- **Shutting down applies the updates already heard.** On SIGTERM or Ctrl+C, the notifications waiting in a source's queue (behind a batch being drawn) were dropped; only a failed batch's retry and the low zooms held back were applied. Now the listener stops listening, sends each source what its connection had already received, and each source applies all of it, within the same 8 s; a LISTEN that hangs at that moment no longer keeps the sources from being told to stop. A catch-up queued but not started keeps its marker for the next start. Anything not yet received from the server is lost as before. See [Shutting down](docs/configuration.md#shutting-down).

## [0.19.0] - 2026-12-27

### Added

- **Connections run with PostgreSQL's JIT off.** PostgreSQL JIT-compiles a query by its estimated cost, and a low-zoom tile query over a large table is estimated far past the thresholds while it runs in a fraction of a second: on a million points, the zoom-0 tile took 1.5 s with JIT on (the server default), 1.4 s of it compiling, and 0.13 s with it off. Every connection tilefeed makes (pools, source and admin pools, memory-backend loads, the LISTEN connection) now runs `SET jit = off` once connected, one round trip per new connection; it is not a startup option, so poolers that reject unknown startup parameters are unaffected, and on PostgreSQL 10 and older, which have no `jit`, it is skipped. `[database] jit = true` (or a source's `database.jit`) keeps the server's setting. See [JIT](docs/configuration.md#jit).

- **Feature ids of any type.** `id_column` may now be a uuid, text, numeric or any other type, not only an integer: such a layer used to draw every feature with id 0, and its updates failed (the lookup cast the id to `bigint`, and the notify function stored it in a `BIGINT`, failing the write itself). A non-integer id's MVT id is the low 53 bits of `hashtextextended(key, 0)` of its key, computed in PostgreSQL, so every backend, render and update agrees and JavaScript clients see it exactly; the key is the id's text, the same in every session (a date or timestamp in ISO 8601 whatever the `DateStyle`, a `timestamptz` at UTC whatever the `TimeZone`), and the notify function sends it, so a writer with other settings than tilefeed's still finds its row; only integers, `uuid`, `text`, `varchar`, `char`, `numeric`, `date`, `time`, `timetz`, `timestamp`, `timestamptz`, `boolean`, `oid`, `name`, `inet`, `cidr`, `macaddr` and `macaddr8` (PostgreSQL's own, not a same-named type in another schema), enums and the `citext` extension's type (and domains over them) have such a key, and `tilefeed validate` reports any other id type with the reason its text may change, as an issue: a setting (`real`, `double precision`, `interval`, `money`, `bytea`), arrays, ranges, multiranges and composites (of dates or floats, say), `reg*` types (`search_path`), types without `=` (`point`, `polygon`); a type tilefeed only doesn't know (`geometry`, `jsonb`) is a warning, printed without failing `validate`; collisions are possible (about n²/2⁵⁴ among n rows) and only make two features share an id hint. Updates look the row up in the column's own type, so its index is used and another spelling of the value (an upper-case uuid) finds it; an id the type rejects is skipped without failing its batch, and a type without `=` is compared as text. Integer ids are unchanged: the same MVT ids, queries, lookup and notification payload, for domains over integers too (at any depth). Rows sharing an id now each have their old place and new place redrawn (before, only one row's), and a notification with a NULL id still clears the row's old place. `sql/setup_notify.sql` sends a non-integer id as a JSON string, so reinstall it for such tables; `tilefeed validate` reports a trigger still running the old function. `generate --resume` starts over if a layer's id column changed between an integer and another type. See [Feature ids](docs/configuration.md#feature-ids).

- **Each source's update status**, in memory and cheap to read: `status` in the admin API's source views (`GET /admin/sources`, `GET /admin/sources/{id}`, a PUT's response), and `GET /status` on the tile port for the config file's sources (`[serve] status`; unset, it follows `[serve] preview`, so `preview = false` keeps the source names hidden there too). It has `state` (`idle`, `updating`, `generating` or `catching_up`), `pending_updates` (notifications heard and not yet drawn: waiting out the debounce, in a batch being drawn or retried, held with a `memory` source's low zooms, or held or let go by a catch-up after a lost connection; back to 0 once each is drawn or given up on), `last_change_at` (when the last notification was heard), `last_update_at` and `last_update_tiles` (the last incremental update; for an on-demand source, when rendered tiles were last dropped), and `last_generate_at` and `last_generate_ms` (the last full generation: at startup, for a watched file, a catch-up's, or a pre-build). Times are RFC 3339 in UTC. A PUT that keeps a source's tiles keeps its status; one with new tiles keeps what waits and the last change. Existing fields and event payloads are unchanged. See [Update status](docs/serving.md#update-status).

### Changed

- **On Linux, other processes of tilefeed's user can't read its secrets in /proc.** The kernel lets any process running as the same user read a dumpable process's `/proc/<pid>/environ`, where the database password, `password_env` variables and the admin token sit, whatever Yama's `ptrace_scope`. tilefeed now calls `prctl(PR_SET_DUMPABLE, 0)` first thing at startup, for every command and before `.env` or the config is read: its `/proc/<pid>/` files belong to root, so processes of its user can't read its environment, open files or memory or attach a debugger or profiler, and a crash leaves no core dump (unless `fs.suid_dumpable` is 2, and then only root can read it). `ps`, `top` and signals work as before; a failing call is logged as a warning and changes nothing. `TILEFEED_DUMPABLE=1` in the process's environment (not `.env`) keeps it dumpable, for core dumps or a debugger. macOS and Windows are unchanged. The programs tilefeed starts (Tippecanoe, ogr2ogr, `aws`, a `[publish]` command, the `--version` checks) are dumpable once they run, so on every OS they no longer inherit tilefeed's secrets: the admin token (`TILEFEED_ADMIN_TOKEN`, `[admin] token_env`), every `password_env` variable (`[database]`, sources, `[updates] listen_database`, admin definitions), with `[admin]` configured every variable starting with its `password_env_prefix`, and the `TILES_` variables of the database passwords, the webhook secret and the Mapbox token; everything else (`PATH`, `AWS_*`, a publish command's own variables) is passed on as before. Still not covered: root with `CAP_SYS_PTRACE`, anything that can read the config file or `.env`, and what a started program is given or reads itself, such as `AWS_*` and a Mapbox publish's upload credentials. See [The environment in /proc](docs/configuration.md#the-environment-in-proc-linux).

### Fixed

- **Linux release binaries run on glibc 2.28+.** The Linux tar.gz files, `.deb` and `.rpm` were built against the runner's glibc (2.39 for v0.18.0), so they failed with "GLIBC_2.39 not found" on Debian 12, Ubuntu 22.04, RHEL/Rocky 8 and 9 and anything older. They are now linked with cargo-zigbuild against glibc 2.28: RHEL/Rocky/AlmaLinux 8, Debian 10, Ubuntu 20.04, Amazon Linux 2023 and newer. The `.deb`s declare the matching `libc6` version (v0.18.0's asked for `libc6 (>= 2.39)` on amd64 and `libc6:arm64 (>= 2.43)` on arm64); the arm64 one is now built on an arm64 runner. Every Linux binary keeps its symbol table, so a panic's backtrace (`RUST_BACKTRACE=1`) names its functions; the `.deb`'s binary used to have it stripped. Before a release is created, the release workflow now installs each Linux file on Rocky Linux 8 and 9, Amazon Linux 2023, Debian 10, 12 and 13 and Ubuntu 20.04 and 24.04 (x86_64 and arm64) and builds tiles with it from a PostGIS reached over verified TLS; the unit tests, built by the same toolchain, run on Debian 10 and Rocky Linux 8 first, including a new one that a panicking request is answered 500 and the server goes on. Run by hand (`workflow_dispatch`), the workflow builds and verifies everything without publishing.
- **The LISTEN reconnect backoff starts over.** It never reset after a good connection, so from a process's sixth lost connection on, every reconnect waited 60 s, and writes made meanwhile reached tiles only after it. A connection that stayed up 60 s now starts it over: the next loss is retried after 2 s again.
- **The LISTEN connection gives up connecting after 10 s.** An attempt the server never answered (a dropped SYN, a stalled proxy) held the listener until the operating system gave up, with nothing listening; it now fails, is retried with backoff, and the connection after it catches up.
- **Tiles rendered before the listener first connects are dropped.** The first connection caught up only when an attempt before it had failed, so an on-demand tile rendered before it (a request answered while the listener was still connecting) could keep a row changed meanwhile. Once it LISTENs, an on-demand source drops the tiles it rendered before, and a render still running then doesn't store its tile; a request after it renders afresh instead of sharing (and caching) that render. Only those: an earlier run's tiles under `serve --skip-generate` stay, and nothing else catches up. See [After a lost connection](docs/configuration.md#after-a-lost-connection).
- **`serve` starts its pre-builds once the listener LISTENs.** A pre-build started before read the tables before anything listened, so a change made until then could stay out of its tiles. One started before anyway (a `watch_files` regeneration, an admin reset or definition) is dropped then like a render: the tiles it copied are deleted, one still copying writes nothing more, and it starts over; an earlier one was cancelled only when the next replaced it, after the batch it was copying, and the tiles it copied stayed. A source added on a channel already LISTENed on keeps its pre-build. An admin reset's pre-build stopped this way, or by a reconnect, starts again as a reset; it used to start without one, so after five crashes it didn't start at all. An admin on-demand source moved to another `channel` gets a fresh render cache. Before, it kept the old one, and tiles it rendered before the listener LISTENed on the new channel stayed, even when a write announced there meanwhile had reached nobody. A first-LISTEN result reaches only the definition it was for, or one that replaced it on the same store.
- **Updates no longer empty the low zooms of a small source.** Below the base zoom points were kept by a hash of their id alone, a share of them: a share of a few points is none. Tippecanoe keeps the first feature of every tile, so a `tippecanoe` source of a handful of points (the default backend) had a point at every zoom until one edit: the update redrew its tiles with tilefeed's thinning and left zooms 0–9 without a tile, untouched points and all. `native`, `memory`, `auto` and `on_demand` sources of few points drew nothing there from the start. Thinning now also keeps each tile's first point in Tippecanoe's order (the quadkey of its position; of label points, the first in the tile), in SQL and in memory alike, so a tile with points always draws one and a small source's low zooms match what Tippecanoe draws. A large source gains one point per tile at most, and a tile of 2,048 rows or more finds its first point by walking the quadtree through the geometry column's spatial index, a few milliseconds whatever the tile (zoom 0 of a million points: 168 ms in all, against 132 ms before this change with PostgreSQL's JIT off). `gdal` sources, whose files GDAL draws with every point at every zoom, are no longer thinned by their updates at all. See [Low-zoom thinning](docs/configuration.md#low-zoom-thinning).
- **A moved or deleted feature leaves no copy in a Tippecanoe or GDAL file.** Both draw features near a tile's edge into the neighbouring tiles' buffer, and an update redrew only the tiles a change touches, so the copies stayed. Updates of `tippecanoe` and `gdal` sources now redraw the tiles whose buffer a change reaches too, across the antimeridian for Tippecanoe, which draws a point at 179.999° in the westernmost tiles as well; their `update_complete` events' `areas` grow by the buffer, so SSE and webhook viewport filters see the neighbouring tiles redrawn. A redrawn tile now draws the points and label points in its buffer as the generator did, so icons and labels beside its edges are no longer cut off, and a `--buffer`/`-b` in `[sources.tippecanoe] extra_args` sets the buffer.

## [0.18.0] - 2026-12-26

### Added

- **`[admin] files_dir`.** When set, the `mbtiles_path` of an admin source serving a file (any backend but `on_demand`) is relative to it instead of `cache_dir`, with the same rules: a relative path (no `..`, nothing absolute), no symlink leading out of it (or into the render caches), one source per file. It must be an existing directory when `serve` starts, and tilefeed never creates, deletes or empties anything in it, so files built by a separate `tilefeed generate` can outlive a process whose `cache_dir` is thrown away. `cache_dir` keeps the render caches and pre-build work files. Unset, nothing changes.
- **`statement_timeout_ms` and `application_name`** in `[database]` and in a source's `database` (config file or admin definition, inheriting `[database]`'s), sent on every connection the process opens to that database: `generate`, updates, renders, the listener. In `[source_pools]` pools a source's own `statement_timeout_ms` replaces `query_timeout_secs` as the statement timeout; `[database]`'s never reaches them. Neither key, nor the password, its variable or the TLS settings, changes a build's fingerprint, so `generate --resume` and a pre-build's crash journal survive a change of them. libpq's `options` key was never read, so there was no way to set either before. Values the server would refuse or alter (a timeout over 2147483647 ms, a name that isn't 1–63 printable ASCII characters) are refused when the config is loaded.
- **`[database] password_env`**, as in a source's `database`: the name of an environment variable the password is read from when the config is loaded, so it needn't be in the file. Not with a non-empty `password`. `[database] password` is now optional (none: trust, peer or certificate authentication); existing configs are unchanged.
- **Tests that an admin source serving a file `generate` built elsewhere takes NOTIFY updates**: after a plain PUT (the file opened as it is, not regenerated), right after a PUT that replaced an on-demand definition, and for an update in flight during that replace.

### Fixed

- **Windows: the admin API shows a file source's `mbtiles_path` as it was given.** A path with a directory came back with `\` (`tiles\parks-1.mbtiles`), which a PUT of the same definition refuses; it is now joined with `/`, as on Linux and macOS.
- **Windows: work and scratch files are locked across processes.** The lock on `<work file>.lock` that keeps another tilefeed process from deleting a running build's work file, building into it, or removing a catch-up's scratch file was Unix only and always succeeded on Windows. It is now the lock file opened with no sharing (deleted when it is closed, also by a process that dies); one something else has open for a moment (an antivirus scan, the search indexer) is tried again for half a second before it counts as held.
- **`generate` with every source on its own `database` no longer connects through `[database]`.** `generate`, and `run` and `serve` when they generate, connected `[database]` first whatever the sources used, so a builder's job file whose sources each have their own `database` (with `password_env`) failed with "password authentication failed" unless `[database]` held a working password too. `[database]` is now connected only when some source is generated through it, or, for `run` and `serve`, when the listener uses it (no `[updates] listen_database`), so a wrong `[database]` still stops them at startup.
- **Environment variables override nested keys.** `TILES_DATABASE__PASSWORD` and the other `TILES_<SECTION>__<KEY>` variables in the docs were never applied (only top-level keys such as `TILES_TIPPECANOE_BIN` were), so `docker compose up`, which sets the database's host and credentials that way, connected to the `config.toml` database instead. `__` now separates a section from its keys. The list keys `[serve] cors_origins`, `[webhook] urls` and `[publish] args` are comma-separated there. Variables without `__` are read as before.
- **Tiles no longer stay stale after the LISTEN connection drops.** PostgreSQL doesn't keep notifications for a listener that isn't connected, so rows written while it reconnected (a database restart, a failover, a dropped network) were never redrawn: rendered on-demand tiles, generated MBTiles and the tile cache kept the old data until a restart. Once the listener LISTENs on every channel again, every source now catches up: on-demand sources drop the tiles they rendered (render cache and tile cache) at once, without a query, and a running pre-build starts over, then `bounds` widens to the data in the background (two sources at a time, one per source, 5 tries); sources tilefeed generates are generated again into `<mbtiles_path>.catchup` (one at a time, within the `[memory]` limits) and swapped into the open file, served from the current one meanwhile, while their notifications wait and are applied over the new tiles (each row once; past 10,000 distinct rows they are let go and the source regenerates again, holding twice as many; never over a newer `watch_files` regeneration, which makes it regenerate again; a `watch_files` regeneration whose updates kept landing no longer swaps in over a catch-up's writes); other sources' updates never wait for it, and a source takes the one regeneration turn only when it isn't busy; held updates are applied 1,000 at a time, and a batch of them given up on catches the source up again instead of being dropped; the catch-up is published and announced once they are in; two processes serving one config don't remove each other's scratch file (it is locked for the whole regeneration); a watched file's regeneration that read the database after the reconnect (and after any rows let go or a catch-up started over) counts as the catch-up; a shutdown stops a regeneration at once, applying what it held, and `<mbtiles_path>.pending-catchup` makes the next start (`serve --skip-generate` and `watch` included) finish a catch-up a stopped or killed process left; admin sources serving a file have every stored tile rendered again, 64 at a time between update batches (rows that aren't tiles of its zooms are passed over). A regeneration that keeps failing falls back to that redraw until the next reconnect, and a redraw given up on is retried. Sources added through the admin API while nothing listened catch up too. SSE clients and webhooks get an `update_complete` without `areas` (or a `generate_complete`); `tilefeed_reconnect_refreshes_total{source,action}` counts each, and `tilefeed_catchup_regenerating`/`tilefeed_catchup_held_updates` show a regeneration holding updates. See [After a lost connection](docs/configuration.md#after-a-lost-connection).
- **A `memory` build killed while regenerating steps the next one down.** A watched file's regeneration (`<mbtiles_path>.regen`) removed its build's crash journal before each attempt, so an attempt killed for running out of memory was retried exactly as before; the journal now stays until a regeneration is swapped in, and startup removes what a regeneration left but its journal.
- **A generation that is dropped stops its tools.** Tippecanoe and ogr2ogr are killed when the generation running them is dropped (shutdown, a regeneration given up) instead of writing on, and each generation exports its GeoJSON into a temporary directory of its own, removed even when it fails or is cancelled, so two generations of one source (a watched file's and a catch-up's) no longer share one. Directories a killed process left are removed before the next export and at startup, also those of an earlier run under the same pid (tilefeed is PID 1 in a container, and a restarted container keeps `/tmp`).

## [0.17.0] - 2026-12-26

### Added

- **Memory backend.** `generation_backend = "memory"` reads each layer from PostGIS once (one query per layer, in one read-only snapshot), holds the rows in RAM (Web Mercator coordinates, an R-tree, interned properties) and cuts every tile from memory in parallel, clipped to the tile plus a buffer. It selects the same features as the native backend, with its thinning, property rules and derived layers; the tiles differ only where documented (clipped geometry, mainly). A geometry collection, never drawn, is in a tile (for its label points) where one of its members touches it. It writes MBTiles like every backend, so PMTiles export, publishing and incremental updates work as before. In the included benchmark (100,000 points and 20,000 polygons, zoom 0–14) it took about 1 s and 11 queries where the native backend took about 19 s and 186,823. See [docs/memory-backend.md](docs/memory-backend.md).
- **`generation_backend = "auto"`** (recommended). Estimates the data's size from the database before loading (rows counted, or the planner's estimate past 200,000; bytes per row measured on a sample), then builds everything in memory when it fits the budget, by chunks when it doesn't (quadtree tiles small enough to fit, down to `max_zoom - 2`, loaded one at a time, every tile below each cut from it and the chunk freed before the next; zooms above the chunks rendered tile by tile from PostGIS), or tile by tile when not even one chunk fits. A load that outgrows the budget anyway is freed and the build re-plans with smaller chunks or tile by tile, keeping the tiles it wrote. The tiles are the same on every path (the tests compare each path, forced re-plans included, with the native backend tile by tile, and with each other): chunks and tiles rendered one by one select rows by bounding box and test them in Web Mercator, as a build in memory does, so a long segment is drawn in every tile it crosses whichever path cut the tile. The path taken and why are logged, in the build status (`mode`, `plan`) and in metrics.
- **Memory budgets.** A build holds at most `[sources.memory] memory_limit_mb` (default 1024), and all builds together at most `[memory] memory_limit_mb` (default 4096), with `[memory] max_concurrent_builds` (default 1) running at once. A build reserves its estimated size before loading and waits while other builds hold the memory it needs. With `generation_backend = "memory"`, a build that would go over stops cleanly and, per `fallback`, fails (default) or generates the source with the `native` or `tippecanoe` backend instead. `bounds` loads only part of a table. Peak memory is logged and reported.
- **Fewer jobs when memory is short.** Builds cut as many tiles at once as fit in the memory left (up to `[memory] threads`): each tile's working memory is measured as it is cut, and the room is the least of the build's budget, the process's limit and, on Linux, the cgroup's limit less its usage (v2 `memory.max`, v1 `memory.limit_in_bytes`) and `MemAvailable`. Decided again at each zoom, each chunk and every few dozen tiles, so it scales back up as memory frees; tiles rendered from PostGIS one by one get the same treatment. The count and why (`8 → 3 jobs: 410 MB available (cgroup), 120.0 MB per job`) are logged, in the build status (`jobs`) and in `tilefeed_memory_build_jobs`.
- **Tile size limits.** Below `max_zoom`, a memory-built tile over `max_tile_bytes` (default 500000) or `max_tile_features` (default 200000) is cut again with smaller features left out and points thinned, until it fits; nothing is dropped at `max_zoom`. `tiny_polygons = "accumulate"` stands unit squares in for polygons too small to draw.
- **Pre-building on-demand sources.** `[sources.memory] prebuild_max_zoom` builds an on-demand source's zooms up to it as `auto` does (in the background under `serve`, before `generate` and `run` return), and keeps rendering deeper zooms on demand. Through the admin API the PUT returns at once, and the source's `state.build` shows the build's state, path, progress, rows, tiles, peak memory, plan, jobs and error; replacing the source cancels or carries it on.
- **Crash-safe builds.** Memory, auto and pre-builds write into a work file beside their output (never the file being served), recording each finished zoom, chunk or tile with its tiles; a generation's tiles, once complete and the work file checked (a damaged one is deleted and the generation fails, the output left as it was), replace the output's in one transaction (a `serve` or `watch` with the file open sees them and keeps writing to it; the work file is renamed only when there is no output yet, or it isn't an MBTiles, or it is damaged and open in no other process; an output another connection holds is waited for, then the generation fails rather than replace it, leaving a work file `generate --resume` finishes from without cutting again), a pre-build's are copied into the render cache. A running build holds an advisory lock on its work file (`<work file>.lock`, Unix), so another tilefeed process neither deletes it nor builds into it, nor counts its running attempt as a crash. Work files an earlier run left are removed at startup rather than resumed (the data may have changed since); `generate --resume` resumes a `memory` or `auto` generation's, when the data hasn't changed, after checking it (`PRAGMA quick_check`, metadata, same definition). Within a build, the attempt after a panic or a stop short of memory resumes what the last finished. Each attempt is journaled beside the work file, and journals survive restarts: one that didn't finish is recorded as a crash at once and steps the next down (fewer jobs, by chunks, smaller chunks, tile by tile, and for a pre-build, on demand only after five crashes in a row), after a backoff (`[memory] crash_backoff_secs`, default 5, doubling). The step shows in the build status (`recovery`, state `disabled`) and in `tilefeed_memory_build_crashes` and `tilefeed_memory_prebuild_disabled` until the definition changes or `POST /admin/sources/{id}/build/reset`. A panic anywhere in a build (walking the tiles, writing them, or a tile's job) is a crash the build retries a step down; a panic in one tile's job is retried, then the tile rendered on its own (and the tiles below it cut either way), and a panic rendering it on its own, while querying or cutting, is retried and then the tile skipped; a panic answering a tile request answers 500. A build that the system can't give the memory for one more tile (the cgroup's limit less its working set, inactive page cache not counted, or `MemAvailable`) stops cleanly and tries again a step down. Shutdown stops builds without counting a crash; a signal is acted on at every step of startup, a second one exits at once, and a `generate` stopped by one exits 130 (SIGINT) or 143 (SIGTERM). MBTiles a crash left open are checked at startup and regenerated if damaged (failing `quick_check`, no metadata, not a database), never because they're busy or open in another process; PMTiles exports are written beside the output and renamed. See [Crashes and recovery](docs/memory-backend.md#crashes-and-recovery).
- **Coalesced low-zoom updates.** For `memory` and `auto` sources, zooms up to `[updates] low_zoom_max` (default 4) are re-rendered at most once per `[updates] low_zoom_debounce_ms` (default 2000), since an edit there touches tiles covering most of the data. A source replaced while they are applied gets them too, and shutting down applies those held back (waiting at most 8 s).
- **More metrics**: `tilefeed_memory_builds_total{source,result}`, `tilefeed_memory_build_duration_seconds`, `tilefeed_memory_build_rows_total`, `tilefeed_memory_build_peak_bytes`, `tilefeed_memory_build_tiles_total`, `tilefeed_memory_features_dropped_total`, `tilefeed_memory_tiles_limited_total{source,result}`, `tilefeed_memory_builds_running`, `tilefeed_memory_reserved_bytes`, `tilefeed_memory_build_path_total{source,path}`, `tilefeed_memory_build_chunks_total`, `tilefeed_memory_build_switches_total`, `tilefeed_memory_build_estimate_bytes`, `tilefeed_memory_build_jobs`, `tilefeed_memory_build_crashes`, `tilefeed_memory_prebuild_disabled`, `tilefeed_memory_build_resumed_units_total`, `tilefeed_memory_tile_panics_total{source,outcome}`, `tilefeed_tile_request_panics_total`, `tilefeed_low_zoom_flushes_total`, and `tilefeed_tile_render_zoom_duration_seconds{zoom}` (tile render time by zoom, every backend).

### Fixed

- **Native generation draws every row of tiles for data reaching a pole.** When a source's data reached -90° or +90° (Antarctica in a world map, say), the native backend tiled only the top row (data reaching the south pole), only the bottom row (the north pole), or nothing below zoom 0 (both), so tiles that held data answered 204. The data extent, grown by a tiny margin before tiling, went just past the pole, where the latitude-to-tile-row conversion flipped sign; latitudes past Web Mercator's ±85.0511° now land in the edge rows, so such data tiles exactly as it would cut at that limit. The bug dates from the quadtree walk in 0.10.0. On-demand rendering and incremental updates of data within ±90° were not affected. Regenerate native sources whose data reaches a pole.
- **Label points of rows without a geometry are tiled.** With `label_point_column`, a row whose geometry is NULL but whose label point isn't has its label point drawn, but the data extent left such rows out, so where one lay outside every other row's extent its tiles were never visited. The extent now includes them (native generation, and `auto` by chunks or tile by tile; a build in memory already did).

## [0.16.0] - 2026-12-26

### Added

- **Sources at runtime (admin API).** With an `[admin]` section (`bind`, a TCP address or Unix socket; `cache_dir`; a bearer token in `TILEFEED_ADMIN_TOKEN`, without which `serve` won't start), `serve` takes `PUT /admin/sources/{id}` (create or replace a source from a full JSON definition), `DELETE /admin/sources/{id}`, `GET /admin/sources[/{id}]` and `GET /admin/health`. Definitions are checked exactly as config file sources are, and a refused PUT leaves the running source serving. A replace swaps atomically: requests already under way finish on the old definition, and cached tiles are dropped only when the change alters them. Ids are `[a-z0-9][a-z0-9_-]{0,63}` and files stay inside `cache_dir`. **Nothing is persisted**: after a restart, PUT the sources again. Off without `[admin]`; existing configs behave as before. See [docs/admin-api.md](docs/admin-api.md).
- **A database per source.** `[sources.database]` (in the config file or a definition) sets the source's own `host`, `port`, `dbname`, `user`, `password` or `password_env`, `sslmode` and `sslrootcert`, each defaulting to `[database]`'s. Sources with identical settings share a pool; pools are small (`[source_pools] max_size`, default 2), open nothing until used, close idle connections (`idle_timeout_secs`, 300) and time out connecting (`connect_timeout_secs`, 5) and querying (`query_timeout_secs`, 30). Passwords never appear in logs, errors, the admin API, metrics or TileJSON.
- **A NOTIFY channel per source.** A source's `channel` overrides `[updates] channel`. One listener connection (`[updates] listen_database`, default `[database]`) LISTENs on every source's channel, follows sources as they come and go, and LISTENs again after reconnecting. Sources on different channels can use the same layer names.
- **Render limits.** On-demand renders are capped per source (`max_concurrent_renders`, default its pool size) and overall (`[serve] max_concurrent_renders`, default 64), so a slow database holds up only its own source's tiles.
- **Metrics**: `tilefeed_sources{origin}`, `tilefeed_source_pools`, `tilefeed_listen_channels`, `tilefeed_renders_in_flight{source}`, `tilefeed_admin_requests_total{endpoint,status}`.

### Fixed

- **Tile coordinates use Web Mercator latitude.** Inside a tile, positions were placed by interpolating linearly between the tile's north and south latitudes instead of projecting to Web Mercator, which put features up to hundreds of tile units out of place at zooms 0 to 4, up to about 12 at zoom 8, and under one from zoom 12. This affected the native and on-demand backends and incremental updates of every backend (Tippecanoe and GDAL tiles from a full generation were right). Regenerate native tiles to correct them; an on-demand source's tiles are rendered again after a restart (one without `--skip-generate`). The low-zoom check that drops lines and polygons under one tile unit measures their height in Web Mercator too (it used the tile's span of latitude), so a part is dropped only when it draws under a unit tall; at the lowest zooms it could be dropped while drawing several units tall, or kept while drawing under one.
- **Polygon holes and multi-part features are placed correctly.** The native encoder (native and on-demand backends, and incremental updates of every backend) wrote the MoveTo starting a feature's second and later rings or parts as a position from the tile's origin instead of from where the previous ring or part ended, as the MVT specification requires, so holes and the later parts of multi-geometries were drawn in the wrong place. Regenerate native tiles to correct them; an on-demand source's tiles are rendered again after a restart (one without `--skip-generate`).

### Changed

- **A notification updates every source that has its layer.** It used to go to the first source declaring the layer name; now every source on its channel with that layer is updated. Updates are applied per source, concurrently, each with its own debounce window, and a failed batch is retried (after 1, 2 and 4 s) before it is given up on.
- **Table, schema and column names containing `"` are a config error.** They never produced working SQL.
- **`[[sources]]` may be left out when `[admin]` is set**, for a `serve` whose sources all come from the admin API. Without `[admin]`, a config with no sources (`sources = []`, which used to load and do nothing) is now an error.

## [0.15.0] - 2026-12-23

### Added

- **Your own NOTIFY channel.** `[updates] channel` sets the channel tilefeed LISTENs on (default `tile_update`), and `notify_tile_update` takes it as an optional third argument (`notify_tile_update('parcels', '', 'tiles_city_a')`; pass `''` as the SRID for none). Instances that share a database each use their own, so one instance's writes no longer clear another's same-named layers. The name is validated (lowercase letters, digits and `_`, at most 63). See [docs/configuration.md](docs/configuration.md).
- **Several point layers per polygon layer.** `label_points = [{ method = "centroid", suffix = "_centroids" }, { method = "point_on_surface", suffix = "_labels" }]` gives one polygon layer as many derived point layers as listed, each with its own method and name. They're generated, updated, thinned and listed in TileJSON like `{name}_labels`. The single-layer keys (`generate_label_points`, `label_point_method`, `label_point_column`) work as before and can't be combined with the list. See [docs/derived-layers.md](docs/derived-layers.md).

### Changed

- **Clashing layer names are a config error.** Within a source, a layer or derived layer whose name another one already uses (such as a layer `parks_labels` next to `parks` with `generate_label_points`) used to silently replace it in tiles and in the Tippecanoe export. `validate` and startup now reject it.

## [0.14.0] - 2026-12-16

### Added

- **Tiles on demand.** `generation_backend = "on_demand"` generates nothing up front: `serve` renders each tile from PostGIS the first time it is requested and stores it, and updates drop the tiles they touch so the next request renders the new rows. Empty tiles aren't stored, concurrent requests for one tile render it once, and two new metrics (`tilefeed_tiles_rendered_total`, `tilefeed_tile_render_duration_seconds`) count the renders. See [docs/configuration.md](docs/configuration.md#on-demand).
- **Watching source files.** A source's `watch_files` lists the files (or directories) its data is read from, such as a GeoPackage behind an OGR_FDW foreign table, whose edits never notify. `watch`, `run` and `serve` poll them (`[updates] file_poll_secs`, default 5) and regenerate the source once a change settles, swapping the result into the open MBTiles in one transaction, then clearing the tile cache and sending `generate_complete`. A file changed while tilefeed was stopped is caught at startup, and a failed regeneration is retried with backoff. See [docs/configuration.md](docs/configuration.md#watching-source-files).

### Changed

- **Native tiles thin out at low zooms, like Tippecanoe's.** Below the base zoom (`[sources.tippecanoe] base_zoom`, else the layer's `max_zoom`), the native encoder used by `native` and `on_demand` generation and by every incremental update now keeps a fraction `drop_rate^-(base - z)` of each layer's points (default rate 2.5, as Tippecanoe's `-r`), chosen in PostgreSQL by a hash of the feature id (points without an id are kept), drops lines and polygons (or parts of them) under one tile unit, and simplifies the rest to tile resolution in Web Mercator, identically in every tile a shape crosses. The base zoom never exceeds a layer's `max_zoom`, and `[sources.tippecanoe] drop_rate` is now validated (a number of at least 0). Tiles at and above the base zoom are unchanged. **This changes existing native output**: low-zoom tiles hold fewer features, and a tile whose features were all thinned away is no longer stored. Set a layer's `drop_rate = 1` and `reduce_low_zooms = false` to keep the old output. On the bench data (`bench/`), 200k points to z12: 3.2 s instead of 9.7 s, 6.4 MB instead of 35 MB, largest tile 53 KB instead of 2.4 MB (Tippecanoe: 5.0 s, 6.7 MB, 55 KB). See [docs/configuration.md](docs/configuration.md#low-zoom-thinning).
- **Per-tile queries use the spatial index.** Native generation, on-demand renders and incremental updates query PostGIS once per tile, and that query wrapped the geometry column in `ST_Transform`, so PostgreSQL scanned the whole table for every tile. A column declared as `geometry(…, 4326)` or `geometry(…, 3857)` now gets an `&&` prefilter on the bare column in front of the exact test, which the GiST index answers; tiles hold the same features (their order within a tile follows the index, and was already arbitrary under a parallel scan). Other SRIDs and unconstrained `geometry` columns are queried as before. The per-tile statements are also prepared once per connection instead of planned on every tile. `bench/` times a full generation against main and Tippecanoe.

### Fixed

- **Publishing after incremental updates** copied the `.mbtiles` without its WAL, so the published file could miss the latest batch. The WAL is now checkpointed into the file before publishing.

## [0.13.1] - 2026-11-11

### Added

- **`[serve] public_url`** sets the address used in TileJSON's tile URLs, for servers behind a proxy or CDN.

### Fixed

- **TileJSON tile URLs** were built from `[serve] host` and `port`, so with the common `host = "0.0.0.0"` (and in Docker) they pointed at an address browsers can't fetch from, and behind a proxy at the internal address. They now use the request's `Host` (and `X-Forwarded-Proto: https`), or `public_url` when set; the response carries `Vary: Host, X-Forwarded-Proto` so shared caches keep them apart.

## [0.13.0] - 2026-11-10

### Added

- **`[updates] listen = false`** turns off LISTEN/NOTIFY: `serve` serves the MBTiles as they are, for sources rebuilt on a schedule instead. `watch` refuses to start with it.

## [0.12.0] - 2026-11-10

### Added

- **Map preview at `/`.** `tilefeed serve` now serves a MapLibre map of every source: layers styled by geometry type with toggles, feature properties on click, framed on the data, the position kept in the URL, and live updates for the current view over `/events`. Turn it off with `[serve] preview = false`. See [docs/serving.md](docs/serving.md#map-preview).
- **TileJSON `bounds` and `center`.** Native generation now writes the MBTiles `bounds` metadata (Tippecanoe already did), incremental updates widen it to cover changed features, and TileJSON reports it. MBTiles files without the metadata get bounds from their stored tiles.

### Changed

- **Big update batches are much faster.** An update used to look up each changed row with its own query before finding the tiles to redraw, so one statement that touched 300 rows meant 300 round trips (about 20 s against a database in another region). It now fetches the bounds of all of a layer's changed rows in one query.

## [0.11.1] - 2026-11-10

### Changed

- **The webhook + SSE demo** (`cargo run --example webhook_sse_demo`) now runs tilefeed's own event bus and viewport filter, so its `/events` matches `tilefeed serve`: `bbox`/`zoom`/`source`, event ids, `since` replay, `ready` and `resync`. It simulates edits in three cities, sends CORS headers so `map.html` opened from disk can connect, and answers tile requests with empty tiles instead of 404s.

### Fixed

- **`srid` was ignored.** Layers whose geometries have no SRID (0) failed everywhere with `ST_Transform: Input geometry has unknown (0) SRID`, and so did every UPDATE or DELETE on their table, because the notify trigger hit the same error. `srid` now sets the SRID of geometries stored without one; geometries with an SRID are still transformed from their own, so an `srid = 4326` copied from the examples changes nothing for them. The trigger takes the SRID as an optional second argument (`notify_tile_update('layer', '3857')`); without it, an SRID-0 row's write succeeds and the notification just carries no old bounds. Re-run `sql/setup_notify.sql` to update the function. `tilefeed validate` reports SRID-0 geometries on a layer without `srid`.

## [0.11.0] - 2026-11-06

### Added

- **Viewport-filtered SSE.** `GET /events?bbox=w,s,e,n&zoom=z&source=name` sends a client only the updates that change tiles in its view: outside the box, or at zooms where the changed layer isn't drawn, they are skipped. Handles antimeridian and unwrapped longitudes from MapLibre/Mapbox `getBounds()`, and overzoom past the source's `max_zoom`. `update_complete` events (SSE and webhooks) now include `areas`, the bounding box and zoom range of each change. Every SSE event now has an `id`. The server keeps the last 256 events, so a client reconnecting with `since=<id>` (or `Last-Event-ID`) gets the updates it missed. A `ready` event marks the end of the replay, and a `resync` event tells the client to reload when the missed events are no longer available. The MapLibre example re-subscribes as the map moves, without losing updates. See [docs/serving.md](docs/serving.md#only-the-changes-in-view).

### Fixed

- **Layers without `properties` failed** in native generation, incremental updates and Tippecanoe export (`SELECT * with no tables specified is not valid`). They now include every column except geometry and geography columns.
- A notification whose old geometry was NULL (or whose `old_bounds` was incomplete) was read as a box at 0,0, so tiles at Null Island were regenerated for nothing.

## [0.10.0] - 2026-11-06

### Added

- **Tile cache.** `serve` keeps tiles in memory with their ETag, in an LRU bounded by `[serve.cache] max_size_mb` (default 64) with an optional `ttl_secs`. Incremental updates clear exactly the tiles they rewrite, right after the MBTiles commit, and commits by other processes (a cron `generate`, a separate `watch`) clear the source within about 2 seconds, detected via SQLite's `data_version`. Only zooms within the source's range are cached. New metrics: `tilefeed_tile_cache_*`.
- **Out-of-range tile coordinates return 404.** `x` or `y` ≥ 2^z (or z > 30) used to wrap around in the TMS flip.
- **Configurable `Cache-Control`.** `[serve] max_age_secs` (default 300, the previous fixed value). `0` sends `no-cache`, so browsers revalidate with the ETag and see updates immediately. 304 responses now carry `Cache-Control` too.
- **Label point method.** Layers with `generate_label_points = true` accept `label_point_method` (`point_on_surface`, the default and previous behaviour, or `centroid` for the center of mass) and `label_point_column` (use an existing point column instead of computing one).
- **TLS to PostgreSQL.** New `[database]` keys `sslmode` (`disable` | `prefer` | `require` | `verify-ca` | `verify-full`, libpq semantics, default `prefer`) and `sslrootcert`. Uses rustls (ring) for both the connection pool and the LISTEN/NOTIFY connection, so managed databases that enforce TLS (Supabase, Neon, RDS, Cloud SQL, Crunchy Bridge) can now be reached. `verify-ca` requires `sslrootcert`; `verify-full` verifies against `sslrootcert` or the bundled webpki roots. Unix-socket hosts never use TLS, as in libpq.
- **Per-layer zoom range**: `min_zoom` / `max_zoom` on `[[sources.layers]]` restrict a layer to part of its source's zoom range (e.g. buildings only from zoom 13). Either may be set alone; derived `_labels` / `_boundary` layers follow their parent. All three backends honour it — Tippecanoe through per-feature `"tippecanoe": {"minzoom", "maxzoom"}` objects, GDAL through the `MINZOOM`/`MAXZOOM` layer creation options, and the native encoder by skipping the layer outside its range. Incremental updates only re-encode tiles inside the changed layer's range and never write a layer into a tile outside it, and TileJSON reports each layer's `minzoom`/`maxzoom`. See [docs/configuration.md](docs/configuration.md#per-layer-zoom-range).

### Fixed

- Incremental updates failed for layers whose `id_column` is `int2`/`int4` (`serial`, `integer`): the feature lookup bound an `i64` parameter against a 32-bit column. The id is now cast to `bigint` and decoded from any integer width.
- Per-layer `min_zoom` / `max_zoom` keys were accepted and silently ignored, so a layer meant for "zoom 10–14" appeared at every zoom of its source. Config loading now also rejects a range with `min_zoom > max_zoom` or one outside the source's range, naming the layer.
- **The native generator no longer walks the whole world.** `generation_backend = "native"` iterated every `x,y` at every zoom and issued a query per tile per layer, so even a 900-row table at z10–15 never finished. It now restricts tiles to the data extent and descends the quadtree only below non-empty tiles, running tile queries concurrently. Output for tiles with data is unchanged.
- Listener reconnect logs now include the underlying cause (e.g. `server does not support TLS`) instead of only the outermost error context.
- Database connections are configured field by field rather than through a `key=value` string, so passwords containing spaces or quotes work for the LISTEN connection.

## [0.9.0] - 2026-09-12

### Added

- **PMTiles export**: `tilefeed export <in.mbtiles> <out.pmtiles>` writes a [PMTiles v3](https://github.com/protomaps/PMTiles/blob/main/spec/v3/spec.md) archive for static hosting on S3, R2, or any CDN — no tile server required. Deduplicates identical tiles, collapses consecutive runs, orders tiles along a Hilbert curve, and builds leaf directories when the root would exceed 16 KiB. Archives are opened read-only (so an immutable or read-only artifact exports fine), tile bytes are staged through a temporary file so memory scales with tile *count* rather than size, and every archive is read back before the command reports success — structurally, and by comparing up to 64 sampled tiles byte-for-byte against the source. See [docs/pmtiles.md](docs/pmtiles.md).

### Fixed

- `tilefeed --version` / `-V` now report the version instead of failing with "unexpected argument"
- **Package manifests are all updated at release time.** The AUR, winget and Chocolatey manifests were frozen at 0.1.0 with literal `__CHECKSUM__` placeholders — only Homebrew and Scoop were maintained. All six are now generated by `scripts/update-manifests.sh`, which the release workflow calls and which can be run by hand to repair a manifest.
- The generated Homebrew formula escaped its Ruby interpolation (`"\#{bin}/tilefeed"`), so `brew test tilefeed` ran a command literally named `#{bin}/tilefeed` and failed. The generated Scoop manifest had its indentation mangled by a dedent `sed`. Both came from embedding heredocs in the workflow YAML.
- Release asset downloads use `curl -f`, retry transient CDN failures, and check each archive's type, so a missing or truncated asset fails the job instead of publishing the checksum of GitHub's HTML error page.
- **`brew install` on Linux arm64 installed an x86_64 binary.** The generated formula had no `on_arm` branch under `on_linux`, so Graviton/Ampere hosts and Docker on Apple Silicon downloaded the x86_64 tarball and got `Exec format error`. The aarch64 Linux asset was being built and published all along, just never referenced.
- A prerelease tag (`v1.2.3-rc1`) would have overwritten the stable manifests with release-candidate URLs and written a `pkgver` that makepkg rejects. Both the release job and the script now refuse anything that is not a plain `MAJOR.MINOR.PATCH`.
- The release job no longer interpolates the tag name into a shell command, and fails loudly if a release changes no manifest at all.

## [0.8.1] - 2026-09-11

This is the first published build of the 0.8 line: 0.8.0 was prepared but never
tagged, so everything under it below ships here too. Anyone on 0.7.x should
upgrade — the HTTP tile server could not start at all in those releases.

### Added

- **`--skip-generate` for `serve` and `run`**: start from the MBTiles already on disk instead of rebuilding it first. Restarts are immediate, Tippecanoe/GDAL are no longer required for a serving-only process, and the server comes up while PostgreSQL is unreachable — the LISTEN/NOTIFY watcher reconnects on its own.
- `tilefeed_startup_info{command,generated}` and `tilefeed_mbtiles_tiles_at_open{source}` metrics, so a scrape shows whether a process regenerated at startup and how many tiles it opened with

### Fixed

- **The HTTP tile server could not start.** `serve` panicked immediately with `Invalid route "/{source}/{z}/{x}/{y}.pbf": Only one parameter is allowed per path segment` — axum does not allow a literal next to a parameter in one path segment. The published URLs are unchanged; the handlers now parse the `.pbf`/`.json` suffix. The tests had declared their own route patterns, which is why this went unnoticed; they now build the same router the binary does.
- Opening a missing or invalid MBTiles file now fails with a clear message naming the file. SQLite was creating an empty database instead, which `serve`, `watch`, `inspect`, and `diff` then treated as real.
- **A dropped PostgreSQL connection killed the process.** Only the *initial* connect retried; a connection lost mid-run closed the notification channel, which the listener reported as a clean exit — ending `serve` and taking the HTTP tile server down with it. Both cases now reconnect with backoff.
- `tilefeed validate` no longer reports success when Tippecanoe or GDAL is missing.

## [0.8.0] - unreleased

Prepared but never tagged; released as part of 0.8.1.

### Added

- **Prometheus metrics**: `GET /metrics` on the tile server, exposing counters, gauges, and histograms for tile serving, full generation, incremental updates, webhook delivery, and artifact publishing
- **Dedicated metrics listener**: `[metrics] port` serves metrics on their own listener instead of the tile port, and makes `watch` and `run` scrapeable — they have no tile server of their own
- `[metrics]` config section (`enabled`, `path`, `host`, `port`); metrics are on by default at `/metrics`
- Metrics documentation with a full metric reference, PromQL examples, and alerting starters (`docs/metrics.md`)

### Fixed

- **Tile `Content-Encoding`**: the server advertised `gzip` on every tile regardless of how it was stored, so tiles generated with Tippecanoe's `no_tile_compression` were undecodable in the browser. The header is now set from the stored bytes.

## [0.7.0] - 2026-03-13

### Added

- **Webhook notifications**: HTTP POST to external URLs on tile generation and incremental updates, with HMAC-SHA256 signing (`X-Tilefeed-Signature` header) and retry with exponential backoff
- **Server-Sent Events (SSE)**: `GET /events` endpoint for live tile refresh in frontends (MapLibre, Leaflet, etc.)
- **Cooldown / throttle**: `cooldown_secs` config to aggregate rapid-fire events per source into a single notification, preventing frontend flooding during bulk database changes
- **Overzoom awareness**: `max_zoom` field in `update_complete` events so frontends can invalidate overzoomed tile views (tiles rendered beyond the source's configured max zoom)
- **Event merging**: accumulated tile counts, zoom levels, and layers during cooldown windows
- MapLibre integration example (`examples/webhook-sse/map.html`)

## [0.1.0] - 2026-03-08

Initial release.

### Added

- Full MBTiles generation from PostGIS via Tippecanoe
- Incremental tile updates using PostgreSQL LISTEN/NOTIFY with debounced batching
- Multiple sources: independent MBTiles outputs with separate layers and zoom ranges
- Native MVT/protobuf encoder with zigzag encoding for all geometry types (Point, LineString, Polygon, Multi*)
- Storage publish backends: local file copy, S3 upload (`aws s3 cp`), custom shell command
- Cross-platform support: Linux, macOS (Intel + Apple Silicon), Windows
- CLI with `generate`, `watch`, and `run` subcommands
- Configuration via TOML file and environment variables (`TILES_` prefix)
- Graceful shutdown on SIGTERM/Ctrl+C
- CI with tests on all platforms, clippy, formatting checks, and release builds
- Local-parks example with end-to-end walkthrough

[Unreleased]: https://github.com/muimsd/tilefeed/compare/v0.20.0...HEAD
[0.20.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.20.0
[0.19.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.19.0
[0.18.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.18.0
[0.17.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.17.0
[0.16.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.16.0
[0.15.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.15.0
[0.14.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.14.0
[0.13.1]: https://github.com/muimsd/tilefeed/releases/tag/v0.13.1
[0.13.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.13.0
[0.12.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.12.0
[0.11.1]: https://github.com/muimsd/tilefeed/releases/tag/v0.11.1
[0.11.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.11.0
[0.10.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.10.0
[0.9.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.9.0
[0.8.1]: https://github.com/muimsd/tilefeed/releases/tag/v0.8.1
[0.7.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.7.0
[0.1.0]: https://github.com/muimsd/tilefeed/releases/tag/v0.1.0
