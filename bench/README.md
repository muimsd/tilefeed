# Generation benchmark

Times a full `generate` of the same PostGIS data with the native generator and
with Tippecanoe, so changes to the native path can be measured against main
and against Tippecanoe.

## Data

`data.sql` builds schema `bench`, deterministic (`setseed`): 40 "towns" with
normally distributed points and small parcels around each, in a 14° × 12° area.

| table | rows (`scale=1`) | geometry |
|---|---|---|
| `points_4326` | 200,000 | `Point, 4326` |
| `parcels_4326` | 50,000 | `Polygon, 4326` |
| `parcels_3857` | 50,000 | the same parcels in `Polygon, 3857` |

## Run

Use a PostGIS image built for your CPU: `postgis/postgis` is amd64 only, and
under emulation on Apple silicon the timings mean little (`imresamu/postgis`
publishes arm64).

```bash
docker run -d --name tilefeed-pg -e POSTGRES_HOST_AUTH_METHOD=trust \
  -p 127.0.0.1:55432:5432 imresamu/postgis:17-3.5
docker exec -i tilefeed-pg psql -U postgres -q -v scale=1 < bench/data.sql

cargo build --release
BENCH_OUT=/tmp/bench bench/run.sh target/release/tilefeed mine native tippecanoe
```

Each row is `label backend source seconds tiles total_bytes max_tile_bytes`.
Sources: `points` (z0–`BENCH_MAX_ZOOM`, default 12), `parcels_4326` and
`parcels_3857` (z6–`BENCH_MAX_ZOOM`). `BENCH_POOL` sets `pool_size` (default 4).

To compare two builds, run each with its own label and the same `BENCH_OUT`,
then check the native tiles hold the same features. `tilefeed diff` compares
bytes, so features in another order count as a change there; `compare.py`
decodes each tile and ignores feature order:

```bash
python3 bench/compare.py /tmp/bench/main-native-points.mbtiles /tmp/bench/mine-native-points.mbtiles
```

The database runs on the same machine, so round trips are almost free; against
a database in another region, per-tile query counts matter far more than here.
Tile counts and sizes differ between native and Tippecanoe by design:
Tippecanoe drops and coalesces features at low zooms, native keeps every one.

## Memory backend against native

`memory.sh` generates one source (100,000 points from z0, 20,000 parcels from
z6, to `BENCH_MAX_ZOOM`, default 12) with each backend given, and reports
wall time, the statements PostgreSQL ran (from `pg_stat_statements`, reset
before each run; the server needs `shared_preload_libraries=pg_stat_statements`)
and the process's peak resident memory (from `/usr/bin/time`):

```bash
docker run -d --name tilefeed-pg -e POSTGRES_HOST_AUTH_METHOD=trust \
  -p 127.0.0.1:55432:5432 imresamu/postgis:17-3.5 \
  -c shared_preload_libraries=pg_stat_statements
docker exec -i tilefeed-pg psql -U postgres -q -v scale=0.5 < bench/data.sql

cargo build --release
BENCH_OUT=/tmp/bench-memory bench/memory.sh target/release/tilefeed native memory
python3 bench/compare.py /tmp/bench-memory/native.mbtiles /tmp/bench-memory/memory.mbtiles --features
```

A backend given as `auto:<n>` builds with `[sources.memory] memory_limit_mb =
n`: `auto:24` is too small for the data's 45 MB and builds by chunks, `auto:1`
fits no chunk and renders tile by tile (`BENCH_MAX_ZOOM=14 bench/memory.sh
target/release/tilefeed native memory auto auto:24 auto:1`).

Each row is `backend seconds tiles total_bytes queries peak_rss_mb`. The memory
backend clips geometry to the tile and the native one doesn't, so compare
their tiles with `--features` (which features each tile holds, with their
properties); see [the memory backend's differences](../docs/memory-backend.md#differences-from-the-native-backend).
