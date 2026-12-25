# Memory backend

`generation_backend = "memory"` reads each layer from PostGIS once, holds the
rows in RAM, and cuts every tile from memory: the approach Tippecanoe takes,
built into tilefeed. The native backend instead sends a query per tile (per
layer); with many tiles that is most of its time.

```toml
[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "memory"

[sources.memory]
memory_limit_mb = 2048        # this build's budget (default 1024)
fallback = "native"           # when the data doesn't fit (default "fail")
```

It needs no external tool, writes the same MBTiles as the other backends (so
[PMTiles export](pmtiles.md), publishing and serving work unchanged), and
updates the tiles incrementally afterwards like the native backend does.

- [How a build runs](#how-a-build-runs)
- [Memory](#memory)
- [Tile limits and low zooms](#tile-limits-and-low-zooms)
- [Pre-building an on-demand source](#pre-building-an-on-demand-source)
- [Live updates](#live-updates)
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
4. **Write.** One writer thread stores the tiles in MBTiles transactions of up
   to 2000 tiles (or 32 MB), while cutting goes on.

Progress, peak memory and each zoom's tile count go to the log; the
[metrics](metrics.md#memory-builds) count builds, rows, tiles and dropped
features.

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

A build that would go over either limit stops loading at once and frees what
it held. Then `fallback` decides:

| `fallback` | What happens |
|---|---|
| `fail` (default) | Generation fails with an error naming the limit to raise (or suggesting `bounds`). |
| `native` | The source is generated with the native backend instead (tile by tile from PostGIS, in bounded memory). |
| `tippecanoe` | The source is generated with Tippecanoe instead (it must be installed). |

`[sources.memory] bounds = [west, south, east, north]` loads (and cuts) only
the features intersecting that box, for a source whose table covers more
than you tile.

The budget covers the loaded data, not the process. Cutting adds a bounded
working set on top: the tiles in flight (each thread's tile, and up to two
write batches of at most 32 MB), and the process itself. The peak each build
reached is logged (`loaded 120000 rows into memory in 0.26s (peak 44.8 MB of
its 1024 MB budget)`), reported in `tilefeed_memory_build_peak_bytes` and in
the admin API's build status: a trial build tells you what a source needs.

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
  neighbouring tiles.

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
fallback = "native"
```

- `serve` starts serving at once and pre-builds in the background, into the
  same render cache. A tile requested before the build reaches it is rendered
  on demand as usual; the build doesn't overwrite tiles that changed since it
  read the data.
- `generate` and `run` pre-build before they return, so the file already holds
  those zooms.
- Tiles rendered on demand are drawn by the same encoder, from a per-tile
  query, so pre-built and on-demand tiles look the same.
- With `fallback = "native"`, a source too large for its budget is pre-built
  tile by tile from PostGIS instead (`"mode": "per_tile"` in its status).
  `fallback = "tippecanoe"` can't pre-build and is refused.
- Pre-builds share `[memory] max_concurrent_builds` and `memory_limit_mb` with
  every other build; a queued one shows `"state": "queued"`.

With the [admin API](admin-api.md), a PUT with `prebuild_max_zoom` starts the
pre-build in the background and returns. Its progress is in the source's
`state.build` (`GET /admin/sources/{id}`): `state` (`queued`, `loading`,
`cutting`, `done`, `failed`, `cancelled`), `progress` (zooms done, 0 to 1),
`rows`, `tiles`, `features_dropped`, `peak_memory_mb` and `error`. Replacing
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
stream of edits would re-render them over and over. For a `memory` source,
the zooms up to `[updates] low_zoom_max` (default 4) are re-rendered at most
once per `[updates] low_zoom_debounce_ms` (default 2000): the first change
starts the wait, and every change arriving meanwhile is applied with it. The
deeper zooms update with each batch as usual. A failed low-zoom re-render is
retried (after 1, 2 and 4 s), so a low-zoom tile is at most one debounce
behind. `low_zoom_debounce_ms = 0` re-renders them with every batch.

## Settings

`[sources.memory]`, per source:

| Field | Type | Default | Description |
|---|---|---|---|
| `memory_limit_mb` | int | 1024 | The most memory this source's build may hold |
| `fallback` | string | `fail` | Too large for the budget: `fail`, `native` or `tippecanoe` (see [Memory](#memory)) |
| `bounds` | `[w, s, e, n]` | data extent | Only load and cut features intersecting this box (degrees) |
| `buffer` | int | `[sources.tippecanoe] buffer`, else 5 | Pixels (of a 256-pixel tile) of geometry kept around each tile when clipping, at most 128 |
| `max_tile_bytes` | int | 500000 | Below `max_zoom`, the most bytes (gzipped) of a tile before features are dropped |
| `max_tile_features` | int | 200000 | Below `max_zoom`, the most features of a tile before features are dropped |
| `tiny_polygons` | string | `drop` | Polygons under one tile unit at reduced zooms: `drop`, or `accumulate` into unit squares |
| `prebuild_max_zoom` | int | unset | `on_demand` sources only: pre-build zooms up to this one in memory |

`[memory]`, for the whole process:

| Field | Type | Default | Description |
|---|---|---|---|
| `max_concurrent_builds` | int | 1 | Builds (and pre-builds) running at once |
| `memory_limit_mb` | int | 4096 | Memory all running builds may hold together |
| `threads` | int | CPU cores | Threads cutting tiles |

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
- **Intersection is tested in Web Mercator.** A long, sparse segment passing
  near a tile corner can count as touching the tile in one backend and not the
  other, since a straight line in degrees isn't one in Mercator.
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
peak memory. With `bench/data.sql` loaded at `-v scale=0.5` (100,000 points,
and 20,000 of its polygons read), on an Apple M4 Pro (12 cores) against
PostGIS 3.5 in Docker on the same machine, one run each:

| Zooms | Backend | Time | Tiles | Queries | Peak memory |
|---|---|---|---|---|---|
| 0–12 | native | 3.3–4.0 s | 6918 | 20469 | 33 MB |
| 0–12 | memory | 0.4 s | 6918 | 5 | 81 MB |
| 0–14 | native | 16.7 s | 51226 | 186823 | 33 MB |
| 0–14 | memory | 0.8 s | 51226 | 5 | 80 MB |

Both backends wrote the same tiles, each with the same features
(`python3 bench/compare.py native.mbtiles memory.mbtiles --features`); the
memory backend's are slightly smaller because their geometry is clipped. The
memory build held 44.8 MB of data. Your numbers will vary with the data, the
database's distance and the machine.
