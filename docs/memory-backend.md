# Memory backend

`generation_backend = "memory"` reads each layer from PostGIS once, holds the
rows in RAM, and cuts every tile from memory: the approach Tippecanoe takes,
built into tilefeed. The native backend instead sends a query per tile (per
layer); with many tiles that is most of its time.

`generation_backend = "auto"` is the recommended setting: it estimates the
data's size first and builds in memory when it fits the budget, by chunks
(one area's rows at a time) when it doesn't, and tile by tile from PostGIS
when not even a small chunk does. Whichever way, it writes the same tiles,
and a load that outgrows the budget doesn't stop the build.

```toml
[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "auto"

[sources.memory]
memory_limit_mb = 768         # this build's budget (default 1024)
```

Both need no external tool, write the same MBTiles as the other backends (so
[PMTiles export](pmtiles.md), publishing and serving work unchanged), and
update the tiles incrementally afterwards like the native backend does.

- [How a build runs](#how-a-build-runs)
- [`auto`: in memory, by chunks or tile by tile](#auto-in-memory-by-chunks-or-tile-by-tile)
- [Memory](#memory)
- [Jobs and memory](#jobs-and-memory)
- [Sizing example](#sizing-example)
- [Tile limits and low zooms](#tile-limits-and-low-zooms)
- [Pre-building an on-demand source](#pre-building-an-on-demand-source)
- [Live updates](#live-updates)
- [Crashes and recovery](#crashes-and-recovery)
- [Settings](#settings)
- [Differences from the native backend](#differences-from-the-native-backend)
- [Benchmark](#benchmark)

## How a build runs

1. **Load.** One `SELECT` per layer, in a single read-only `REPEATABLE READ`
   transaction (one consistent snapshot of every layer), read in batches of
   2000 rows through a cursor, without a statement timeout. Each row's
   geometry arrives as WKB, is projected to Web Mercator once, and is stored
   as flat coordinates. Properties are interned: a key or value repeated over
   many rows is stored once. Derived layers (label points, boundary lines) are
   computed by PostGIS in the same query, exactly as the native backend
   computes them, and thinning positions of points too. Rows with a NULL
   geometry are skipped; geometry PostGIS can't express as plain WKB (curves)
   is counted and skipped with a warning.
2. **Index.** An R-tree over every geometry's bounding box.
3. **Cut.** Zoom by zoom from `min_zoom` to `max_zoom`, the tiles of the
   data's extent are cut in parallel (`[memory] threads`): the R-tree gives the
   candidates, each is tested exactly against the tile, clipped to the tile
   plus its buffer, simplified and encoded with the same MVT encoder,
   property rules and thinning as the native backend. A tile is visited only
   below a parent that had features, as with the native backend.
   As many tiles are cut at once as memory allows (see
   [Jobs and memory](#jobs-and-memory)).
4. **Write.** One writer thread stores the tiles in MBTiles transactions of up
   to 2000 tiles (or 32 MB, less on a small budget), while cutting goes on,
   into a work file beside the output whose tiles go into the output when
   the build is complete (see [Crashes and recovery](#crashes-and-recovery)).

Progress, peak memory and each zoom's tile count go to the log; the
[metrics](metrics.md#memory-builds) count builds, rows, tiles and dropped
features.

## `auto`: in memory, by chunks or tile by tile

Before loading anything, `auto` estimates what the data will take. For each
layer it counts the rows (up to 200,000; past that, the planner's estimate is
taken if higher) and loads a sample of 1000 of them to measure what a row
takes in memory. The estimate is counted 1.25 times over, plus the store's
fixed overhead. The budget is `[sources.memory] memory_limit_mb`, or
`[memory] memory_limit_mb` if lower; loaded data may take three quarters of
it, the rest is for cutting.

- **The estimate fits:** everything is loaded and cut in memory, as with
  `generation_backend = "memory"`.
- **It doesn't:** the build goes by chunks. A chunk is a tile of the quadtree,
  from zoom 0 down to `max_zoom - 2` at most. Each tile's rows are estimated
  from the planner's estimate for its bounding box (plus the clip buffer),
  corrected by how far off the planner was for the whole layer. The first
  tiles whose estimate fits become chunks; a tile that doesn't fit is split
  into its four children. Chunks are loaded one at a time, and each is freed
  before the next loads, so memory stays at one chunk's size: its rows (those
  touching the tile and its buffer) are loaded, every tile below it is cut,
  from its zoom (or `min_zoom`) to `max_zoom`, and written.
- **Zooms above the chunks** are rendered tile by tile from PostGIS (a query
  per tile and layer, with the same encoder), as are tiles whose data doesn't
  fit any chunk. Those zooms hold few tiles. A thinned copy of the data for those zooms isn't kept: its size couldn't be
  bounded in advance.
- **Not even one chunk fits** at `max_zoom - 2`, or there is no estimate (the
  database couldn't give one), or `max_zoom` is below 2: the whole source is
  rendered tile by tile.

A load that outgrows the budget after all (the estimate was wrong) doesn't
fail the build. The load is freed, estimates are raised (at least doubled,
and at least to what the load showed), and the build re-plans: a full load
goes by chunks; a chunk above `min_zoom` is split, and a chunk at `min_zoom` or
deeper has its own tile rendered from PostGIS and its children planned again. Tiles
already written stay; none is cut twice.

However it builds, the tiles are the same: the test suite builds one source
with the native backend and with `auto` in memory, by chunks, tile by tile
and with estimates made wrong on purpose (so loads outgrow the budget
mid-build), and compares every tile's features, chunk edges and features
crossing chunks included.

A layer whose geometry column has an SRID other than 4326 or 3857 (or none
declared) has no bounding-box test the planner can estimate; its rows are
taken as spread evenly over the data's extent.

Tiles rendered one by one hold their tile's rows while they are cut, as the
native backend does. The budget decides how many run at once, but a single
low-zoom tile over dense data holds most of it, budget or not: give `auto` a
budget its low zooms fit in, or start the source at a deeper `min_zoom`.

A chunk loads the rows whose bounding box meets its tile and clip buffer
(in Web Mercator, as a box in degrees reaching the pole for the edge rows),
so every row drawn across any tile below it is loaded, however long its
segments: a straight segment in Mercator bends away from its line in
degrees, but never out of its bounding box. A tile rendered on its own is
selected the same way, and its rows tested in Mercator as a build in memory
tests them, so every path draws a feature in the same tiles.

Which way a build went, and why, is logged (`Source 'parcels': building by
chunks (zoom 0-14): estimated 58 MB, over the 18 MB data may take of its
24 MB budget`, then `Build of source 'parcels' complete (by chunks: 8 chunks
at zoom 5-6, 8 tiles rendered tile by tile)`), shown in the admin API's build
status (`mode` and `plan`, see [the admin API](admin-api.md)) and counted in
`tilefeed_memory_build_path_total`, `tilefeed_memory_build_chunks_total` and
`tilefeed_memory_build_switches_total`.

## Memory

A build holds the loaded rows, their coordinates, the interned properties and
the index. Roughly, per row: 40 bytes plus 56 per geometry (a derived label
point or boundary is one more), 16 per coordinate, 12 per ring, about 50 for
its index entry, and its properties' share of the interned strings. The
memory is counted as it is allocated, so the reported figure is what the
store actually holds, and the build stops as soon as it would go over its
budget:

- `[sources.memory] memory_limit_mb` (default 1024) caps one build.
- `[memory] memory_limit_mb` (default 4096) caps all builds of the process
  together, so several sources (or admin API sources pre-building at once)
  can't add up past it. Builds reserve from it as they grow.
- `[memory] max_concurrent_builds` (default 1) builds run at once; the others
  wait their turn.

With `generation_backend = "memory"`, a build that would go over either limit
stops loading at once and frees what it held. Then `fallback` decides (`auto`
has no `fallback`: it builds by chunks or tile by tile instead):

| `fallback` | What happens |
|---|---|
| `fail` (default) | Generation fails with an error naming the limit to raise (or suggesting `bounds`). |
| `native` | The source is generated with the native backend instead (tile by tile from PostGIS, in bounded memory). |
| `tippecanoe` | The source is generated with Tippecanoe instead (it must be installed). |

`[sources.memory] bounds = [west, south, east, north]` loads (and cuts) only
the features intersecting that box, for a source whose table covers more
than you tile. Tiles of the source rendered one by one from PostGIS (by
`auto`, pre-builds, on-demand renders and updates) are held to it too.

The budget covers the loaded data and the cutting: the tiles being cut and
the writer's batches (up to four, of at most 32 MB, a sixteenth of what the
data leaves on a small budget). Not covered: the process itself, and one tile
when even one doesn't fit (a build always cuts at least one). The peak each
build reached is logged (`loaded 120000 rows into memory in 0.26s (peak
44.8 MB of its 1024 MB budget)`), reported in
`tilefeed_memory_build_peak_bytes` and in the admin API's build status: a
trial build tells you what a source needs.

A build reserves its estimated size before it loads. When other builds hold
the memory it would need, it waits for them to give some back (`"state":
"queued"`) rather than start and run out; with none running, it starts.

## Jobs and memory

A build cuts as many tiles at once as fit in the memory left, up to
`[memory] threads`. Each tile's working memory is measured as it is cut (the
rows it selects, the encoded features, the protobuf and the gzipped tile,
and for a tile rendered from PostGIS the rows the query returned), and a job
is counted as 1.5 times the largest of this zoom and the last. The memory
left is the least of:

- what the build's budget leaves after its data and the writer's batches;
- what `[memory] memory_limit_mb` leaves after every build's reservations;
- on Linux, what the system can still give: the cgroup's limit less its
  working set (`memory.max` minus `memory.current` with cgroup v2,
  `memory.limit_in_bytes` minus `memory.usage_in_bytes` with v1, each less
  the inactive page cache, `inactive_file` or `total_inactive_file` in
  `memory.stat`, which the kernel reclaims first: writing a large MBTiles
  fills it), and `MemAvailable` from `/proc/meminfo`, whichever is lower.

Jobs = that memory divided by one job's, at most the configured threads and
at least one. A build's first tiles are cut one at a time, to be measured. The
count is decided again at each zoom, each chunk, and every 32 tiles a job
cuts (8 a job renders from PostGIS), so it goes back up as memory frees. Tiles rendered from PostGIS are held to the
connection pool too (`pool_size`). The native backend's renders run in
PostGIS and hold little in tilefeed; they stay at `pool_size` at once.

A change is logged (`Source 'parcels': 8 → 3 jobs: 410 MB available (cgroup),
120.0 MB per job`), shown in the build status (`jobs`) and in
`tilefeed_memory_build_jobs`.

## Sizing example

A container with 2 GB, building one `auto` source:

```toml
[memory]
memory_limit_mb = 1024        # every build together
threads = 8

[[sources]]
name = "parcels"
generation_backend = "auto"
# ...

[sources.memory]
memory_limit_mb = 768
```

- The build's budget is 768 MB. Data estimated at up to 576 MB (three
  quarters) is loaded at once. The benchmark's data below takes about 370
  bytes a row, so roughly 1.2 million such rows fit; heavier geometry or more
  properties fit fewer.
- Larger data goes by chunks, each estimated at up to 576 MB, zooms above
  them tile by tile.
- What the data leaves (at least 192 MB, less the writer's batches) is for
  jobs. The benchmark's jobs measured 0.6 to 1.5 MB each, so all 8 threads run;
  a low-zoom tile over dense data holds every row it selects and takes much
  more, and fewer run.
- The other 1 GB is for the rest of the process (serving, the tile cache)
  and headroom. If the container gets close to its limit anyway, the cgroup's
  figure is what jobs are measured against, and fewer run.

## Tile limits and low zooms

Below the source's `max_zoom`, a tile is held to `max_tile_bytes` (gzipped,
default 500000) and `max_tile_features` (default 200000). A tile over either
is cut again, harder, up to ten times:

- each round leaves out lines and polygons whose bounding box is under 2, 4,
  8, … tile units both ways, smallest first, and simplifies the rest at least
  half that coarsely;
- from the second round, points are thinned too: half of those left each
  round, by the same id hash as [low-zoom thinning](configuration.md#low-zoom-thinning),
  so what remains is evenly spread and the same points are kept in
  neighbouring tiles. The tile's first point is always kept, as in low-zoom
  thinning.

A round that would leave the tile empty isn't taken. A tile still over the
limits after the last round is written anyway and counted as `oversize`. At
`max_zoom` nothing is ever dropped: every feature is in its tile, however
large (tiles over the limits there are counted as `oversize` too).

The tile limits come on top of the regular low-zoom generalization, which
works as in the native backend: points thin out below the base zoom with
`drop_rate` (`base_zoom`, `drop_rate` from `[sources.tippecanoe]` or the
layer), and lines and polygons under one tile unit are left out and the rest
simplified (`reduce_low_zooms`, `simplify_tolerance`). With
`tiny_polygons = "accumulate"`, polygons too small to draw aren't simply
dropped: their areas add up, and each time the sum reaches one tile unit, a
one-unit square stands in for them, so a dense area of tiny polygons still
shows at low zooms.

Every feature taken out by the limits is counted in
`tilefeed_memory_features_dropped_total`, each reduced tile in
`tilefeed_memory_tiles_limited_total{result="reduced"}`.

## Pre-building an on-demand source

An [on-demand](configuration.md#on-demand) source renders each tile from
PostGIS when first requested. Its low zooms are the costly ones: a z2 tile
reads most of the table. `prebuild_max_zoom` builds zooms `min_zoom` through
it in memory and leaves the deeper ones on demand:

```toml
[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 0
max_zoom = 18
generation_backend = "on_demand"

[sources.memory]
prebuild_max_zoom = 10
memory_limit_mb = 512
```

- `serve` starts serving at once and pre-builds in the background, into a
  work file, from when the listener LISTENs on the source's channel (at once
  with `[updates] listen = false`): a build that read the tables before would
  miss the changes made until then, which nobody announces (one started
  before anyway, by a `watch_files` regeneration, a reset or an admin
  definition, is dropped and started over then: see
  [After a lost connection](configuration.md#after-a-lost-connection)). Once complete, its tiles are copied into the render cache, 2000
  per transaction; until then those zooms render on demand as usual. The copy
  keeps tiles the cache already has (rendered on demand or by an update
  meanwhile, from data at least as new) and leaves out tiles whose data
  changed since the build read it.
- `generate` and `run` pre-build before they return, so the file already holds
  those zooms.
- Tiles rendered on demand are drawn by the same encoder, from a per-tile
  query, so pre-built and on-demand tiles look the same.
- A pre-build goes as [`auto`](#auto-in-memory-by-chunks-or-tile-by-tile)
  does: in memory when the data fits the budget, by chunks or tile by tile
  when it doesn't (`mode` in its status). `fallback` doesn't apply to it.
- Pre-builds share `[memory] max_concurrent_builds` and `memory_limit_mb` with
  every other build; a queued one shows `"state": "queued"`.

With the [admin API](admin-api.md), a PUT with `prebuild_max_zoom` starts the
pre-build in the background and returns. Its progress is in the source's
`state.build` (`GET /admin/sources/{id}`): `state` (`queued`, `loading`,
`cutting`, `done`, `failed`, `cancelled`, `disabled`), `mode`, `progress` (0
to 1), `rows`, `tiles`, `features_dropped`, `peak_memory_mb`, `plan` (why it
took its path, chunks, switches), `jobs`, `recovery` (see
[Crashes and recovery](#crashes-and-recovery)) and `error`. Replacing
the source with a definition that draws the same tiles and has the same
`[sources.memory]` settings lets a running build carry on; any other change
cancels it and starts a new one, and deleting the source cancels it.

## Live updates

After a build, notifications update the tiles as with the native backend
(the rows touched are read from PostGIS for each affected tile and cut by the
memory encoder; nothing is held in memory between updates). For an
on-demand source, the affected tiles are dropped at once, to be rendered on
the next request.

At low zooms one edit touches tiles that cover very many features, and a
stream of edits would re-render them over and over. For a `memory` or `auto` source,
the zooms up to `[updates] low_zoom_max` (default 4) are re-rendered at most
once per `[updates] low_zoom_debounce_ms` (default 2000): the first change
starts the wait, and every change arriving meanwhile is applied with it. The
deeper zooms update with each batch as usual. A failed low-zoom re-render is
retried (after 1, 2 and 4 s), so a low-zoom tile is at most one debounce
behind. `low_zoom_debounce_ms = 0` re-renders them with every batch. A
[sync](configuration.md#syncs) applies them at once.
Shutting down applies the changes held back at once rather than dropping
them, with the updates still queued (waiting at most 8 seconds; past that they are logged as not applied,
and those tiles are redrawn by the next change there or the next
generation). A source replaced meanwhile gets them too.

## Crashes and recovery

A large build is the likeliest thing to get tilefeed killed for its memory.
These builds (`memory`, `auto` and pre-builds) are written so that a crash
never leaves a damaged or half-built file being served, and so that a
definition that keeps crashing the process stops being tried the same way.

**Work files.** A build never writes into the file a source serves. A
generation writes `<mbtiles_path>.build` beside its output. Once complete,
the work file is checked (`PRAGMA quick_check`, metadata): a damaged one
is deleted and the generation fails, leaving the output as it was (the
next build starts afresh). Then its tiles replace the output's in one transaction on the output itself, as
a [watched file's](configuration.md#watching-source-files) regeneration does, so a `serve` or
`watch` that has the file open sees the new tiles at once (and clears its
cache, as for any write by another process) and keeps writing its updates
to the file it serves; the work file is then deleted. When there is no
output yet, or the output isn't an MBTiles at all, or the output itself is
damaged (fails `quick_check`, has no metadata, SQLITE_CORRUPT) and no
other process has it open, the work file is renamed to it. The swap writes the tiles once
more, through the output's WAL, so it needs that much free disk for a
moment. An output another connection is writing to (SQLITE_BUSY) is waited
for (5 seconds, three times), and a damaged one another process has open
isn't replaced: then the generation fails rather than replace a file that
is in use, and its work file stays as it is, so `generate --resume` puts
its tiles in place without cutting them again.

**Another process.** A build holds a lock on `<work file>.lock` (an
advisory `flock` on Unix; on Windows the file opened with no sharing),
removed with the lock, for as long as it runs. Another
tilefeed process neither deletes that work file (at startup, or cleaning
up) nor builds into it: a second build into the same work file (the same
config file source, or admin source and definition) fails with `another tilefeed process is building '…' into …`, and its
running attempt is not taken for a crash. On other platforms there is no
lock: don't run two builds of one source at once there. A pre-build writes `<mbtiles_path>.prebuild`
(a config file source) or `<cache_dir>/builds/<id>-<fingerprint>.prebuild`
(an [admin](admin-api.md) source) and is copied into the render cache once
complete (see [Pre-building](#pre-building-an-on-demand-source)). With the
tiles, each transaction records the units of work they finish, in tables of
the work file's own (dropped before the tiles go into the output): a whole zoom (a build in
memory), a chunk, or a tile rendered on its own (those are committed in
batches, every 2000 tiles or after 2 seconds, whichever comes first).

**Starting afresh.** A work file left from before is not resumed by
default: its tiles show the data as it was when they were cut, and changes
made since (while tilefeed was down, nothing listened) would be lost. So
`serve`, `run` and `watch` remove the work files of config sources at
startup, and the admin API those in `<cache_dir>/builds/`, keeping their
journals (below); a build that finds one anyway (an earlier build in the
same process stopped) discards it, logging so. A `watch_files`
regeneration removes its own before and after.

Within one build, the attempt after a panic or a stop short of memory
(below) resumes what the last one finished.

**`generate --resume`** resumes the work files `memory` and `auto`
generations left when an earlier `generate` was killed or ran out of
memory, **as long as the data hasn't changed since**: tiles already cut are
kept as they are. The work file is checked first (SQLite replays its WAL;
`PRAGMA quick_check`; metadata and progress readable; same definition), and
the units it has are skipped: a build in memory loads the data again but
doesn't cut finished zooms; chunks and tiles already done aren't loaded or
rendered again. The definition is compared by a fingerprint of everything
that changes the tiles: the definition without `mbtiles_path`,
`memory_limit_mb`, `fallback`, `channel`, `watch_files` and
`max_concurrent_renders`, plus the zooms built and tilefeed's version. The
work file also records the kind of [feature ids](configuration.md#feature-ids)
each layer's id column gave (an integer column's values, or another type's
hashes), since that comes from the database rather than the definition. A
changed definition, other id kinds, or a file that fails the check, is
discarded and the build starts over. Pre-builds never resume another run's work file.

**Crash journal.** Each attempt is recorded in `<work file>.json` before it
starts (source, fingerprint, work file, jobs, budget, attempt number,
crashes so far) and marked when it ends. If the next attempt finds the
journal still saying `running` (and holds the work file's lock, so no other
process is running it), the process died mid-build; it logs

```
Previous build of 'parcels' did not finish (attempt 1, 1 crash(es) in a row); stepping down to half the jobs
```

and records the crash at once, so it's counted once even if this attempt
never begins (stopped while it waits), and steps down, one step per crash
in a row:

| Crashes in a row | Next attempt |
|---|---|
| 0 | The usual build |
| 1 | Half the jobs (`[memory] threads` / 2), every path still allowed |
| 2 | Never all the data at once: by chunks (or tile by tile), half the jobs |
| 3 | Chunks chosen as if four times their estimated size (one zoom deeper), half the jobs |
| 4 | Tile by tile from PostGIS, half the jobs |
| 5 and more | A pre-build is not run: its tiles render on demand. A generation stays tile by tile, which must still produce its file |

An attempt after a crash first waits `[memory] crash_backoff_secs` (default
5), doubled for each crash in a row after the first, at most ten minutes.
The plan's `reason` says the build stepped down; the build status shows
`recovery` (`attempt`, `crashes`, `step`, `resumed_units`, `panics`). A
disabled pre-build has `state` `disabled` and an `error` saying so, and
`tilefeed_memory_prebuild_disabled` is 1, until the definition changes, the
admin API resets it (`POST /admin/sources/{id}/build/reset`, for config file
sources too), or its journal is deleted. A finished build starts the count
over and removes its work file and journal.

**Shutting down** (SIGTERM, Ctrl+C) cancels running builds, also during the
startup generation: they are recorded as interrupted, not crashed (their
work files stay for a `generate --resume`). A signal is acted on at every
step of startup (generating, publishing, checking files a crash left open),
and a second one exits at once. A `generate` stopped this way exits with
status 130 (SIGINT) or 143 (SIGTERM), not 0, so a script or scheduler
running it doesn't take it for finished; `serve`, `watch` and `run` exit 0.

**Running short of memory.** Before each batch of tiles, a build that is
down to one job checks what the system can still give (the cgroup's limit
less its working set, or `MemAvailable`; Linux only, see
[Jobs and memory](#jobs-and-memory)). When that is less than one
tile has been measured to need, the build stops before it is killed, logs
`stopped before running out of memory: one tile needs about … MB, and cgroup
leaves … MB`, records the attempt as stopped (a crash, for the ladder) and
tries again a step down.

**Panics.** A panic cutting one tile is caught: the tile is cut again, and
if it panics again, rendered from PostGIS on its own; tile by tile, it is
rendered again, and if it panics again, left out (an on-demand request
renders it later); the tiles below it are cut all the same. Each is logged and counted
(`tilefeed_memory_tile_panics_total{outcome}`); the build and the process go
on. A panic elsewhere in an attempt is recorded as a crash and the next
attempt runs a step down (at most six times in one process): in walking the
tiles, in the thread writing them, or rendering a tile on its own outside
its retries. A panic while
answering a tile request answers that request `500` and is counted in
`tilefeed_tile_request_panics_total`.

**Files a crash left.** At startup, `serve`, `watch` and `run` check every
MBTiles whose WAL or rollback journal is still beside it (so it wasn't
closed cleanly): opening it replays the WAL, then `PRAGMA quick_check` and
its metadata are checked. One that fails those checks (or isn't a database,
or has no `tiles` table) is removed and generated again (an on-demand
source's prepared afresh). One that can't be checked (another connection
holds it: SQLITE_BUSY; unreadable) is left as it is, with a warning. One
another process has open (a WAL connection's lock on its `-shm`, or a lock
on the database; Unix only) has its WAL there because it's in use, and
isn't checked. A PMTiles export writes
`<output>.partial` and renames it over the output once verified; a
leftover `.partial` or `.tiles-staging` file is removed by the next export
to that output.
The admin API keeps `<cache_dir>/builds/` across restarts for the journals,
so a definition that crashed the process steps down when it is PUT again,
and removes one no source uses once it has been left alone for an hour
(checked hourly); DELETE removes the source's work file and journal, and a
re-PUT with another definition the old one's.

## Settings

`[sources.memory]`, per source:

| Field | Type | Default | Description |
|---|---|---|---|
| `memory_limit_mb` | int | 1024 | The most memory this source's build may hold |
| `fallback` | string | `fail` | `generation_backend = "memory"` only. Too large for the budget: `fail`, `native` or `tippecanoe` (see [Memory](#memory)) |
| `bounds` | `[w, s, e, n]` | data extent | Only load and cut features intersecting this box (degrees) |
| `buffer` | int | `[sources.tippecanoe] buffer`, else 5 | Pixels (of a 256-pixel tile) of geometry kept around each tile when clipping, at most 128 |
| `max_tile_bytes` | int | 500000 | Below `max_zoom`, the most bytes (gzipped) of a tile before features are dropped |
| `max_tile_features` | int | 200000 | Below `max_zoom`, the most features of a tile before features are dropped |
| `tiny_polygons` | string | `drop` | Polygons under one tile unit at reduced zooms: `drop`, or `accumulate` into unit squares |
| `prebuild_max_zoom` | int | unset | `on_demand` sources only: pre-build zooms up to this one, as `auto` builds |

`[memory]`, for the whole process:

| Field | Type | Default | Description |
|---|---|---|---|
| `max_concurrent_builds` | int | 1 | Builds (and pre-builds) running at once |
| `memory_limit_mb` | int | 4096 | Memory all running builds may hold together |
| `threads` | int | CPU cores | Threads cutting tiles: the most tiles a build cuts at once (fewer when memory is short) |
| `crash_backoff_secs` | int | 5 | Wait before a build that follows a crash, doubling with each crash in a row, at most 600 s; 0 for none (see [Crashes and recovery](#crashes-and-recovery)) |

`[updates]`: `low_zoom_max` (default 4) and `low_zoom_debounce_ms` (default
2000), see [Live updates](#live-updates).

## Differences from the native backend

The memory backend selects the same features for each tile as the native
backend (a feature is in a tile when its geometry intersects the tile), keeps
the same properties and thins the same points. The test suite builds the same
data with both and compares every tile's features. Where the tiles differ:

- **Geometry is clipped** to the tile plus `buffer`. The native backend writes
  each intersecting geometry whole. A feature crossing many tiles is therefore
  much smaller in each.
- **A polygon's boundary layer is drawn only where the boundary is.** A tile
  entirely inside a large polygon has the polygon but no boundary line; the
  native backend writes the whole ring into every tile the polygon touches.
- **Coordinates come from WKB**, at full precision; the native backend reads
  GeoJSON rounded to 9 decimal places. A point exactly on a tile edge can land
  one tile unit apart.
- **Intersection is tested in Web Mercator**, where the tiles are drawn. The
  native backend has PostGIS test it in degrees, where a straight segment
  runs elsewhere: between two points 6° of longitude and latitude apart
  around 48° N, the two lines are about 0.09° apart at the middle. A long,
  sparse segment is in the tiles it is drawn across here; natively, in those
  its line in degrees crosses, which leaves it out of some tiles it is drawn
  across (and in some it isn't).
- **Feature and layer order** within a tile can differ; polygon rings are
  always written with the winding the MVT specification requires.
- **`bounds` metadata** comes from the loaded coordinates rather than
  `ST_Extent`.
- **Tile limits** (`max_tile_bytes`, `max_tile_features`, `tiny_polygons`) are
  only in this backend.

As in the native backend, geometry collections aren't drawn.

## Benchmark

`bench/memory.sh` generates the same source with each backend and reports
time, the queries PostgreSQL ran (`pg_stat_statements`) and the process's
peak memory; `auto:24` builds with `memory_limit_mb = 24`. With
`bench/data.sql` loaded at `-v scale=0.5` (100,000 points, and 20,000 of its
polygons read), zooms 0–14, on an Apple M4 Pro (12 cores) against PostGIS 3.5
in Docker on the same machine (which was running other work: times varied
between runs), three runs each:

| Backend | Time | Tiles | Queries | Peak memory | How it built |
|---|---|---|---|---|---|
| native | 19.1–20.1 s | 51226 | 186823 | 32–33 MB | tile by tile |
| memory | 0.8–1.3 s | 51226 | 11 | 79–81 MB | in memory |
| auto | 0.8–2.8 s | 51226 | 11 | 78–81 MB | in memory |
| auto, 24 MB budget | 1.7–3.1 s | 51226 | 92 | 48–52 MB | 8 chunks at zoom 5–6, 8 tiles above them tile by tile |
| auto, 1 MB budget | 57.8–67.1 s | 51226 | 205489 | 28 MB | tile by tile, one at a time |

Every build wrote the same tiles, each with the same features
(`python3 bench/compare.py native.mbtiles auto.mbtiles --features`); the
memory encoder's are slightly smaller because their geometry is clipped. The
full load held 44.8 MB of data, estimated beforehand at 58 MB. With 24 MB,
chunks of at most 18 MB were loaded one at a time, and 7 to 12 tiles were cut
at once as memory allowed. With 1 MB no chunk fits, and the budget has room
for one tile's work at a time, so tiles are rendered one by one where the
native backend runs `pool_size` (4) at once. Your
numbers will vary with the data, the database's distance and the machine.
