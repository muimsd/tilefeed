# tilefeed

![CI](https://github.com/muimsd/tilefeed/actions/workflows/ci.yml/badge.svg)
![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)

Dynamic vector tiles from PostGIS and GDAL files: **MBTiles generation + incremental updates + HTTP serving + storage publish**.

## Architecture

```
PostGIS ───┬──┬── Tippecanoe ──┐
OGR_FDW ───┤  ├── GDAL ────────┤
           │  ├── Native Rust ─┤── MBTiles ─────────────┬── Built-in HTTP server
           │  └── In memory ───┘                        ├── Local copy
           │                                            ├── S3 upload
           └── LISTEN/NOTIFY ── Debounce ── MVT encode ─├── Mapbox Studio
                                                        ├── Custom command
                                                        ├── Webhooks (HTTP POST)
                                                        ├── SSE (Server-Sent Events)
                                                        └── PMTiles export (static hosting)

Every stage ──────────────────────────────────────────────── Prometheus /metrics
```

Full generation exports PostGIS layers through one of four backends (Tippecanoe, GDAL, native Rust querying tile by tile, or in memory: each layer read once and every tile cut from RAM) to produce MBTiles. Incremental updates listen for PostgreSQL notifications, debounce and deduplicate affected tiles, re-encode them as MVT protobuf, and write them into the existing MBTiles file. The built-in HTTP server serves tiles directly from MBTiles with ETag caching and TileJSON metadata.

## Why tilefeed?

| Tool | Approach | How tilefeed differs |
|------|----------|---------------------|
| **pg_tileserv** | Serves tiles on-the-fly from PostGIS, no caching or pre-generation. | tilefeed pre-generates tiles into MBTiles for predictable latency and CDN-friendly serving. |
| **Martin** | Full-featured tile server with many backends, but more complex to deploy. | tilefeed is a focused pipeline that generates, serves, and incrementally updates MBTiles. |
| **t-rex** | Similar pre-generation approach but tightly coupled to its own built-in HTTP server. | tilefeed decouples generation from serving — use the built-in server or bring your own. |
| **Tippecanoe cron** | Periodic full re-runs via cron or CI. Misses real-time updates and wastes work. | tilefeed adds incremental updates via PostgreSQL LISTEN/NOTIFY, regenerating only affected tiles. |

## Features

- Cross-platform: Linux, macOS, and Windows
- Four generation backends: [Tippecanoe](docs/tippecanoe.md), GDAL (ogr2ogr), the native Rust MVT encoder, and [in memory](docs/memory-backend.md)
- [Memory backend](docs/memory-backend.md): `generation_backend = "memory"` reads each layer from PostGIS once and cuts every tile from RAM in parallel, within a memory budget (with a fallback to native or Tippecanoe when the data doesn't fit), holding low-zoom tiles to a size and feature limit; `generation_backend = "auto"` (recommended) builds in memory when the data fits and by chunks or tile by tile when it doesn't, with as many tiles at once as memory allows; it can also pre-build an on-demand source's low zooms in the background
- [Tiles on demand](docs/configuration.md#on-demand): `generation_backend = "on_demand"` skips generation and renders each tile from PostGIS the first time it is requested, for datasets too large to tile up front
- Multiple sources: separate MBTiles outputs with independent layers and zoom ranges
- [Sources at runtime](#sources-at-runtime-admin-api): an opt-in admin API adds, replaces and removes sources while `serve` runs, each with its own database role and NOTIFY channel, for one process serving many tenants
- [Per-layer zoom ranges](docs/configuration.md#per-layer-zoom-range) (`min_zoom`/`max_zoom`) within a source, honoured by every backend and by incremental updates
- Incremental tile regeneration using PostgreSQL LISTEN/NOTIFY with debounced batching
- [Watching source files](docs/configuration.md#watching-source-files): a source read from a GeoPackage, shapefile or other file through OGR_FDW regenerates when the file changes (`watch_files`)
- [TLS to PostgreSQL](docs/configuration.md#database) (`sslmode`, `sslrootcert`) for managed databases such as Supabase, Neon, RDS and Cloud SQL
- Built-in HTTP tile server with ETag caching, CORS, configurable `Cache-Control`, and [TileJSON 3.0.0](docs/serving.md)
- [Map preview](docs/serving.md#map-preview) at `/`: every source on a MapLibre map, framed on the data, with feature popups and live updates as rows change
- [Update status](docs/serving.md#update-status) per source (`GET /status`, and `status` in the admin API): how many updates are waiting, when the data last changed, and when its tiles were last updated or generated
- [In-memory tile cache](docs/serving.md#tile-cache) for `serve`, cleared tile by tile as updates land, and per source when another process writes the MBTiles
- [Derived geometry layers](docs/derived-layers.md): auto-generated label points (point on surface, centroid, or your own point column) and boundary lines from polygons
- Native generator that only visits tiles inside the data's extent, descending the quadtree below non-empty tiles
- Geometry simplification (Douglas-Peucker) with per-zoom scaling
- Per-zoom property filtering to reduce tile sizes at low zooms
- Storage backends: local copy, S3, [Mapbox Studio](https://docs.mapbox.com/api/maps/uploads/), custom command
- [Webhook notifications](docs/serving.md#webhooks) with HMAC-SHA256 signing and configurable cooldown
- [Server-Sent Events](docs/serving.md#server-sent-events-sse) (`GET /events`) for live tile refresh in frontends, optionally [filtered to the map's viewport](docs/serving.md#only-the-changes-in-view) so a client only hears about changes it can see
- [Prometheus metrics](docs/metrics.md) (`GET /metrics`) for tile serving, generation, updates, webhooks, and publishing
- [PMTiles export](docs/pmtiles.md) for static hosting on S3/R2/any CDN — no tile server needed
- CLI tools: `inspect`, `validate`, `diff` for MBTiles diagnostics
- Docker support with multi-stage build
- `--skip-generate` for fast restarts: serve an existing MBTiles without rebuilding, PostGIS, or Tippecanoe
- Auto-reconnect on PostgreSQL connection loss with exponential backoff, then a catch-up of every source for the changes no notification announced meanwhile
- WAL mode for concurrent MBTiles reads during writes

## Installation

### Prerequisites

- PostgreSQL with [PostGIS](https://postgis.net/) extension
- [Tippecanoe](https://github.com/felt/tippecanoe) — only if using `generation_backend = "tippecanoe"` (default)
- [GDAL](https://gdal.org/) — only if using `generation_backend = "gdal"`
- Neither needed for `generation_backend = "native"`, `"memory"` or `"on_demand"`

### Homebrew (macOS / Linux)

```bash
brew tap muimsd/tilefeed
brew install tilefeed
```

### Scoop (Windows)

```powershell
scoop bucket add tilefeed https://github.com/muimsd/tilefeed
scoop install tilefeed
```

### Debian / Ubuntu (.deb)

Debian 10+ and Ubuntu 20.04+, amd64 (`tilefeed_amd64.deb`) or arm64 (`tilefeed_arm64.deb`):

```bash
curl -LO https://github.com/muimsd/tilefeed/releases/latest/download/tilefeed_amd64.deb
sudo dpkg -i tilefeed_amd64.deb
```

### Fedora / RHEL (.rpm)

RHEL, Rocky and AlmaLinux 8+, Amazon Linux 2023 and Fedora, x86_64:

```bash
curl -LO https://github.com/muimsd/tilefeed/releases/latest/download/tilefeed-x86_64.rpm
sudo rpm -i tilefeed-x86_64.rpm
```

### Cargo

```bash
cargo install tilefeed
```

### Docker

```bash
docker build -t tilefeed .
docker run -v ./config.toml:/data/config.toml tilefeed serve
```

### From source

Requires [Rust 1.70+](https://rustup.rs/) and `protoc` (protobuf compiler).

```bash
# Install protoc
# Linux: sudo apt-get install -y protobuf-compiler
# macOS: brew install protobuf
# Windows: choco install protoc

git clone https://github.com/muimsd/tilefeed.git
cd tilefeed
cargo build --release
# Binary: target/release/tilefeed
```

### Pre-built binaries

Download from [GitHub Releases](https://github.com/muimsd/tilefeed/releases):

| Platform | Binary |
|----------|--------|
| Linux x86_64 | `tilefeed-x86_64-unknown-linux-gnu` |
| Linux ARM64 | `tilefeed-aarch64-unknown-linux-gnu` |
| macOS Apple Silicon | `tilefeed-aarch64-apple-darwin` |
| macOS Intel | `tilefeed-x86_64-apple-darwin` |
| Windows x86_64 | `tilefeed-x86_64-pc-windows-msvc` |

The Linux binaries, `.deb` and `.rpm` need glibc 2.28 or later: RHEL/Rocky/AlmaLinux 8, Debian 10, Ubuntu 20.04, Amazon Linux 2023 and anything newer. Each release is tested on those and on the latest Debian and Ubuntu before it is published. Alpine and other musl distributions aren't supported; build from source or use Docker there.

## Usage

### Commands

```bash
tilefeed generate            # full tile generation from PostGIS
tilefeed generate --resume   # resume memory/auto builds a killed run left (data unchanged)
tilefeed watch               # watch LISTEN/NOTIFY for incremental updates
tilefeed run                 # generate then watch
tilefeed serve               # generate, start HTTP server, and watch
tilefeed serve --skip-generate  # serve the existing MBTiles immediately (no rebuild)
tilefeed inspect <file>      # inspect MBTiles metadata and statistics
tilefeed export <in> <out>   # export MBTiles to a PMTiles archive
tilefeed validate            # validate config against the database
tilefeed diff <a> <b>        # compare two MBTiles files
tilefeed -c other.toml serve # use alternate config file
```

If running from source: `cargo run --release -- serve`

## Quick Start

### 1. Set up database + triggers

```bash
createdb geodata
psql -d geodata -c "CREATE EXTENSION IF NOT EXISTS postgis"
psql -d geodata < sql/setup_notify.sql
```

Attach the trigger to each source table:

```sql
CREATE TRIGGER tile_update_trigger
    AFTER INSERT OR UPDATE OR DELETE ON your_table
    FOR EACH ROW
    EXECUTE FUNCTION notify_tile_update('your_layer_name');
```

The trigger layer name must match a `[[sources.layers]].name` in config.
The table's `id` column may be of any type (integer, uuid, text, …); see
[Feature ids](docs/configuration.md#feature-ids).

### 2. Configure

```toml
[database]
host = "localhost"
port = 5432
user = "postgres"
password = "postgres"
dbname = "geodata"
# sslmode = "require"   # managed databases; verify-full also checks the certificate

[serve]
host = "0.0.0.0"
port = 3000
# max_age_secs = 0      # browsers revalidate every tile (ETag), so edits show at once

# [serve.cache]
# max_size_mb = 64      # in-memory tile cache, on by default

# [metrics]
# port = 9090   # dedicated metrics listener; omit to serve /metrics on the tile port

# [webhook]
# urls = ["https://example.com/hooks/tilefeed"]
# secret = "my-signing-secret"
# cooldown_secs = 300

[[sources]]
name = "basemap"
mbtiles_path = "./basemap.mbtiles"
min_zoom = 0
max_zoom = 14
# generation_backend = "native"  # no external tools needed
# generation_backend = "auto"    # in memory, by chunks or tile by tile, as it fits
# generation_backend = "on_demand"  # render tiles when requested, nothing up front

[[sources.layers]]
name = "buildings"
table = "buildings"
geometry_column = "geom"
id_column = "id"
srid = 4326
properties = ["name", "type", "height"]
simplify_tolerance = 0.00001
generate_label_points = true

[[sources.layers.property_rules]]
below_zoom = 8
exclude = ["height"]
```

See [full configuration reference](docs/configuration.md) for all options.

### 3. Run

```bash
# Full rebuild + serve + watch, then open http://localhost:3000/ for the map preview
tilefeed serve

# Or step by step:
tilefeed generate   # build MBTiles
tilefeed watch      # incremental updates only

# Restart without rebuilding — serves the existing MBTiles right away,
# needs neither Tippecanoe nor a reachable database to start
tilefeed serve --skip-generate
```

## Sources at runtime (admin API)

One `serve` process can serve many tenants' sources, added and removed while it
runs. Add an `[admin]` section (it's off without one) and a token:

```toml
[admin]
bind = "127.0.0.1:3001"                  # or a Unix socket path
cache_dir = "/var/lib/tilefeed/sources"
# token_env = "TILEFEED_ADMIN_TOKEN"     # default
```

```bash
export TILEFEED_ADMIN_TOKEN="$(openssl rand -hex 32)"
tilefeed serve

curl -X PUT http://127.0.0.1:3001/admin/sources/tenant-42 \
  -H "Authorization: Bearer $TILEFEED_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"generation_backend": "on_demand", "min_zoom": 0, "max_zoom": 14,
       "channel": "tenant_42",
       "database": {"user": "tenant_42", "password_env": "TILEFEED_PG_TENANT_42"},
       "layers": [{"name": "parks", "schema": "tenant_42", "table": "parks"}]}'
# tiles: http://localhost:3000/tenant-42/{z}/{x}/{y}.pbf
```

A definition is a `[[sources]]` entry as JSON, checked exactly as a config file
is; a bad one is refused with the reason and the running source keeps serving.
A replace swaps the source atomically, dropping its cached tiles only when the
change alters them. Each source can have its own database settings (pooled,
small and lazy, with connect and query timeouts) and its own NOTIFY channel (one
listener connection LISTENs on all of them), and its own cap on concurrent
renders, so a slow tenant database doesn't hold up the others. Passwords never
appear in logs, errors, the API, metrics or TileJSON.

**Nothing is persisted**: after a restart only the config file's sources exist,
and whatever manages the sources must PUT them again. See the
[admin API reference](docs/admin-api.md) for the endpoints, JSON shapes, status
codes and errors.

## Documentation

| Doc | Description |
|-----|-------------|
| [Configuration Reference](docs/configuration.md) | All config fields, sections, and generation backends |
| [Tippecanoe Settings](docs/tippecanoe.md) | Fine-tuning Tippecanoe tile generation |
| [Memory Backend](docs/memory-backend.md) | Generating in memory: `auto`, budgets, jobs, tile limits, pre-building on-demand sources |
| [Tile Serving](docs/serving.md) | Built-in HTTP server, SSE, webhooks, and external alternatives |
| [Admin API](docs/admin-api.md) | Adding, replacing and removing sources at runtime |
| [Metrics](docs/metrics.md) | Prometheus metrics, scrape setup, and example queries |
| [PMTiles Export](docs/pmtiles.md) | Single-file archives for static hosting |
| [Derived Layers](docs/derived-layers.md) | Auto-generated label points and boundary lines |
| [OGR_FDW Integration](docs/ogr-fdw.md) | Using external data sources via PostgreSQL FDW |

## Incremental Flow

1. PostgreSQL trigger emits `pg_notify('tile_update', ...)`
2. tilefeed debounces notifications into a batch
3. Events are routed to every source on the notification's channel that has its layer
4. Affected tiles are derived from new/old feature bounds
5. Tiles are regenerated and written into the source's MBTiles, and exactly those tiles are dropped from the server's tile cache
6. MBTiles artifact is published if `publish_on_update = true`
7. Webhook and SSE consumers are notified with affected zooms, tile counts, `max_zoom` for overzoom awareness, and the changed `areas`; SSE clients that subscribed with a viewport only hear about changes inside it

Notifications sent while the LISTEN connection is down are lost, so after reconnecting tilefeed brings every source up to date: on-demand sources drop what they rendered, generated sources are regenerated and swapped in while their current tiles are served (updates made meanwhile held and applied on top), and admin sources serving a file have their stored tiles redrawn. No restart needed; see [After a lost connection](docs/configuration.md#after-a-lost-connection).

## Support

<a href="https://www.buymeacoffee.com/muimsd" target="_blank"><img src="https://cdn.buymeacoffee.com/buttons/v2/default-green.png" alt="Buy Me A Coffee" style="height: 60px !important;width: 217px !important;" ></a>

## License

MIT
