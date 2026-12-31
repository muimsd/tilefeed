# Tile Serving

tilefeed includes a built-in HTTP tile server for development and production use.

## Built-in Server

Start the server with the `serve` command, which generates tiles, starts an HTTP server, and watches for incremental updates:

```bash
tilefeed serve
tilefeed -c myconfig.toml serve
```

### Map preview

Open `http://localhost:3000/` (the server's address) for a map of your sources:

- **Every layer, styled by geometry type:** fills and outlines for polygons, lines, and points, one colour per layer. Toggle layers in the panel; click a feature to see its properties.
- **Framed on the data:** the map opens on the source's `bounds` from TileJSON. The position is kept in the URL, so reloading or sharing the link keeps the view, and `?source=name` picks the source.
- **Live:** it subscribes to `/events` for the current view, so editing a row in PostGIS redraws the map within the debounce window, and the panel lists the updates that arrived.

It loads MapLibre GL JS from unpkg.com and has no basemap, so nothing else leaves the browser. Set `preview = false` under `[serve]` to turn it off (`/` then returns 404).

### Serving without rebuilding

By default `serve` runs a full generation before it serves anything, so a restart
re-runs Tippecanoe over every source. Pass `--skip-generate` to serve the MBTiles
already on disk:

```bash
tilefeed serve --skip-generate
```

This changes three things:

- **Startup is immediate** — no generation, however large the sources are. (One
  exception: the first open of a file Tippecanoe just produced materializes its
  `tiles` view into a writable table, which copies every tile once. Subsequent
  starts skip that.)
- **No external tools are required.** Tippecanoe and GDAL are only checked for when
  a run will actually generate, so a serving-only container needs neither installed.
- **The database is not needed to start.** Tiles are served straight away; the
  LISTEN/NOTIFY watcher connects in the background and retries with backoff, so
  incremental updates resume by themselves once PostgreSQL is reachable.

The MBTiles file has to exist — `tilefeed generate` builds it. Starting with a
missing or non-MBTiles file fails immediately with a message naming the source,
rather than serving an empty database.

Two metrics describe what a process did at startup:

```
tilefeed_startup_info{command="serve",generated="false"} 1
tilefeed_mbtiles_tiles_at_open{source="basemap"} 41532
```

The tile count is a snapshot taken in the background just after startup, so it
never delays the first request — and it does not move as incremental updates write
new tiles.

`run --skip-generate` does the same for the watch-only pipeline; it is equivalent
to `watch`, and exists so a deployment already running `run` can switch by adding a
flag rather than changing its command.

### Endpoints

| Endpoint | Description |
|----------|-------------|
| `GET /` | [Map preview](#map-preview) of every source, with live updates |
| `GET /{source}/{z}/{x}/{y}.pbf` | Serve a vector tile (MVT protobuf) |
| `GET /{source}.json` | TileJSON 3.0.0 metadata |
| `GET /events` | Server-Sent Events stream for live tile updates; optional `bbox`, `zoom`, `source` and `since` ([details](#only-the-changes-in-view)) |
| `GET /health` | Health check (returns `ok`) |
| `GET /status` | [Update status](#update-status) of each config file source: updates waiting, the last change, update and generation |
| `GET /metrics` | [Prometheus metrics](metrics.md) (enabled by default, unless `[metrics] port` moves them to their own listener) |

Sources added through the [admin API](admin-api.md) are served on the same routes, resolved per request: a source added is served by the next request, one removed is a 404. The preview at `/` and `GET /status` list only the config file's sources.

### Update status

`GET /status` tells, for each source of the config file, whether updates are waiting and how many, when its data last changed, and when its tiles were last updated or generated. It is read from memory (nothing touches the database or the MBTiles), so it can be polled. `[serve] status = false` turns it off (`404`); unset, it follows `[serve] preview`, so a server with `preview = false` doesn't list its sources here either. Like the tiles, it answers any origin (the tile CORS settings apply), so on a publicly bound server anyone can read the config sources' ids and when they change: set `status = false` there unless that is fine (the admin API shows the same status behind its token). Sources added through the [admin API](admin-api.md) aren't listed (their ids may identify tenants); the admin API shows the same object as `status` in each [source view](admin-api.md#update-status).

```json
{
  "sources": [
    {
      "id": "parks",
      "status": {
        "state": "updating",
        "pending_updates": 3,
        "last_change_at": "2026-12-26T09:30:00.250Z",
        "last_update_at": "2026-12-26T09:29:41.912Z",
        "last_update_tiles": 12,
        "last_generate_at": "2026-12-26T08:00:03.004Z",
        "last_generate_ms": 41250,
        "last_sync": null
      }
    }
  ]
}
```

| Field | |
|---|---|
| `state` | What the source is doing, the first that applies: `catching_up` (bringing it up to date after the listener lost its connection: regenerating, redrawing its stored tiles, or applying the updates held meanwhile; see [After a lost connection](configuration.md#after-a-lost-connection)), `generating` (a `watch_files` regeneration, or a [pre-build](memory-backend.md#pre-building-an-on-demand-source)), `updating` (`pending_updates` > 0), else `idle`. |
| `pending_updates` | Notifications heard and not yet drawn (below). `0` once every one is drawn or given up on. |
| `last_change_at` | When the last notification for one of the source's layers was heard. It is when tilefeed heard it, not the commit time (a notification doesn't carry one). |
| `last_update_at`, `last_update_tiles` | When the last incremental update finished, and how many tiles it covered (as an `update_complete` event's `tiles`). For an on-demand source, when rendered tiles were last dropped for an update, and the tile places it dropped (after a lost connection, when every rendered tile was dropped, and how many were stored). The low zooms a `memory` source holds back finish as an update of their own. A catch-up's redraw counts too. |
| `last_generate_at`, `last_generate_ms` | When the last full generation finished, and how long it took: at startup (`serve` without `--skip-generate`), for a changed watched file, after a lost connection, or a finished pre-build. |
| `last_sync` | The last [sync](configuration.md#syncs) the source reached: its `token`, when it was reached (`at`), and whether nothing is known to be missing from its tiles (`complete`). `null` until one is reached. |

Times are RFC 3339 in UTC, to the millisecond, and `null` until it happens in this process (the status starts empty at every start: `serve --skip-generate` has no `last_generate_at` until something regenerates).

**What `pending_updates` counts.** Every notification routed to the source, once for each source that has its layer, duplicates included: three edits of one row inside one debounce window count 3, and all three stop counting when the batch that draws the row is written. A notification counts from when the listener hears it while it
- waits in the source's queue or out the [debounce](configuration.md#updates) (`debounce_ms`), or is in the batch being drawn;
- waits for a retry of its batch after a failure (each batch is retried 3 times, after 1, 2 and 4 seconds);
- waits with the low zooms a `memory` source holds back for `low_zoom_debounce_ms` (only a change that has some: a layer whose `min_zoom` is above `low_zoom_max` doesn't);
- is held while its source regenerates after a lost connection, or was let go by that catch-up (past its limit, or a held batch given up on): then until the catch-up that reads it from the database is done.

It stops counting when its tiles are written (for an on-demand source: dropped), when its batch is given up on after its retries, when its source is removed, or when the process stops (which first applies what was already heard, for up to 8 seconds: [Shutting down](configuration.md#shutting-down)). A notification naming a layer no source has, or one that doesn't parse, never counts.

### Features

- **ETags** — SHA-256 based content hashing with `If-None-Match` / 304 Not Modified support
- **CORS** — Configurable origins or wildcard (default)
- **Tile cache** — tiles are kept in memory with their ETag, so repeat requests skip SQLite entirely. Tiles are cleared from the cache as soon as an update rewrites them (see [Tile cache](#tile-cache))
- **Cache-Control** — `public, max-age=300` on tile responses by default; set `max_age_secs` (`0` sends `no-cache`)
- **TileJSON 3.0.0** — Auto-generated from source config, includes derived layers (`_labels`, `_boundary`). Its tile URLs use the address the client reached the server at (the `Host` header, `https` behind a proxy that sends `X-Forwarded-Proto`), or `public_url` when set, never a bind address like `0.0.0.0`. Also includes `bounds`/`center` once the source has tiles. Bounds come from the MBTiles `bounds` metadata (written by Tippecanoe and native generation, and widened by incremental updates); for older files without it, from the stored tiles
- **Content-Encoding** — `gzip` is advertised only when the stored tile bytes are actually gzipped
- **[Prometheus metrics](metrics.md)** — Request counts, bytes served, and read latency per source

### Configuration

```toml
[serve]
host = "0.0.0.0"     # bind address (default: 127.0.0.1)
port = 3000           # port (default: 3000)
cors_origins = ["http://localhost:8080"]  # omit for wildcard
max_age_secs = 300    # Cache-Control max-age for tiles; 0 sends no-cache (default: 300)

[serve.cache]
enabled = true        # in-memory tile cache (default: true)
max_size_mb = 64      # size budget; least recently used tiles are evicted (default: 64)
# ttl_secs = 3600     # expire entries even if unchanged (default: unset)

[metrics]
enabled = true        # expose /metrics (default: true)
path = "/metrics"     # metrics path (default: /metrics)
# port = 9090         # serve metrics on their own listener instead of the tile port
```

### Tile cache

`serve` keeps recently requested tiles in memory, including empty (204) tiles, together with their ETag. A cache hit costs neither a SQLite read nor a hash.

Old tiles are cleared from the cache as the data changes:

- **Incremental updates.** After the updater commits a batch to MBTiles, it clears exactly the tiles it rewrote or deleted, so the next request reads the new tile. A request that read the store just before the commit is not allowed to put the old tile back in the cache.
- **Writes by other processes.** If something else commits to a source's MBTiles file (a cron `generate`, a separate `watch`, a manual edit), the server notices within about 2 seconds and clears that source's cached tiles. It checks SQLite's `data_version`, which changes only when another connection commits. This does not cover a file that is *replaced* (renamed over) rather than written to: the server keeps reading the file it opened, with or without the cache, so restart `serve` after swapping files.
- **TTL.** `ttl_secs` expires entries even when nothing changed, as an extra safety net.

Only tiles at zooms the source has (`min_zoom`..`max_zoom`) are cached, so requests outside that range can't push real tiles out. Coordinates that don't exist at their zoom (`x` or `y` ≥ 2^z) get a 404.

The cache only clears tiles held by this server. Browsers and CDNs keep their own copies for `max_age_secs`. For live-updating maps, set `max_age_secs = 0` (`Cache-Control: no-cache`): clients revalidate each tile with its ETag, unchanged tiles cost a 304 served from memory, and changed tiles show up immediately.

Metrics: `tilefeed_tile_cache_requests_total{result="hit|miss|expired"}`, `tilefeed_tile_cache_bytes`, `tilefeed_tile_cache_evictions_total`, `tilefeed_tile_cache_invalidations_total`.

## Server-Sent Events (SSE)

The `GET /events` endpoint provides a live stream of tile update events using [Server-Sent Events](https://developer.mozilla.org/en-US/docs/Web/API/Server-sent_events). Frontends can subscribe to this stream to refresh tiles automatically when data changes.

### Event Types

**`update_complete`** — Sent after incremental tile updates:

```json
{
  "event": "update_complete",
  "source": "basemap",
  "tiles_updated": 42,
  "affected_zooms": [10, 11, 12, 13, 14],
  "max_zoom": 14,
  "layers_affected": ["buildings", "roads"],
  "areas": [
    { "bbox": [2.3412, 48.8530, 2.3431, 48.8544], "min_zoom": 13, "max_zoom": 14 },
    { "bbox": [2.2950, 48.8580, 2.2990, 48.8600], "min_zoom": 0, "max_zoom": 14 }
  ]
}
```

`areas` lists where the change happened: the bounding box (`[west, south, east, north]`, EPSG:4326) of each changed feature's new and old geometry, with the zoom range its layer is encoded at. In a `tippecanoe` or `gdal` source, whose files draw features near a tile's edge into the neighbouring tiles' buffers, each box is grown by that buffer at the area's lowest zoom, and for Tippecanoe, whose buffer goes on across the antimeridian, a box reaching past ±180° gets a second one on the other side. An event carries at most 64 areas; beyond that they are merged into larger boxes, which can only widen the region, never narrow it. An empty `areas` means the extent is unknown and should be treated as "anywhere".

After the LISTEN connection to PostgreSQL is re-established, each on-demand source, and each admin source serving a file, sends an `update_complete` with empty `areas` once it has [caught up](configuration.md#after-a-lost-connection) on the changes no notification announced, so every map refetches its tiles.

**`generate_complete`** — Sent after a full tile generation, including the regeneration that brings a generated source up to date after a lost LISTEN connection:

```json
{
  "event": "generate_complete",
  "source": "basemap",
  "duration_ms": 5000
}
```

The `max_zoom` field helps frontends handle overzooming — tiles at zoom levels beyond `max_zoom` are rendered by upscaling tiles from `max_zoom`, so those views should also be invalidated.

### MapLibre Example

```javascript
const es = new EventSource('http://localhost:3000/events');
es.addEventListener('update_complete', (e) => {
    const data = JSON.parse(e.data);
    const source = map.getSource(data.source);
    if (source) {
        source.setTiles([`http://localhost:3000/${data.source}/{z}/{x}/{y}.pbf?_t=${Date.now()}`]);
    }
});
```

A full MapLibre integration example is available at `examples/webhook-sse/map.html`.

To try it without a database, `cargo run --example webhook_sse_demo` serves the same `/events` (viewport filter, ids, replay, `ready`/`resync`) with simulated edits around Paris, Tokyo and New York, and receives its own webhooks on port 9000. Open `map.html` and zoom in on one of those cities to see only its updates arrive.

### Only the changes in view

By default every client receives every event. A client can instead subscribe with what it is showing, and the server then sends only the updates that change tiles in that view:

```
GET /events?bbox=<west>,<south>,<east>,<north>&zoom=<zoom>&source=<name>[,<name>]
```

| Parameter | Meaning |
|---|---|
| `bbox` | The visible area in degrees. Longitudes may be unwrapped past ±180 (as `getBounds()` returns them after panning across the antimeridian), or `west > east` for a view that crosses it. |
| `zoom` | The map's zoom, fractional is fine. Updates to layers not drawn at that zoom are skipped (a `min_zoom = 13` buildings layer doesn't wake a client at zoom 8). Above the source's `max_zoom` the client is overzooming, so changes at `max_zoom` count. |
| `source` | Only these sources. Unknown names are rejected. |

Every parameter is optional and they combine. With `zoom`, the view is widened to the edges of the tiles that cover it, because the map draws whole tiles. Changes at `floor(zoom)` and one level deeper count, since 256px sources and zoom transitions show tiles a level below the integer zoom. `generate_complete` and updates without `areas` always pass the viewport check, since they may have changed anything. Invalid values return `400` with the reason.

The view is fixed for the life of the connection, so re-subscribe when the map moves. Pass the id of the last event you received as `since`, and the server first replays the updates you missed while reconnecting that touch the new view. The same code works in MapLibre GL JS and Mapbox GL JS:

```javascript
let es, lastId = null;
function subscribe() {
    if (es) es.close();
    const b = map.getBounds();
    const bbox = [b.getWest(), b.getSouth(), b.getEast(), b.getNorth()].join(',');
    const since = lastId ? `&since=${lastId}` : '';
    es = new EventSource(`${server}/events?bbox=${bbox}&zoom=${map.getZoom()}&source=basemap${since}`);
    es.addEventListener('ready', (e) => { lastId = e.lastEventId; });
    es.addEventListener('resync', () => { lastId = null; refresh('basemap'); });
    for (const type of ['update_complete', 'generate_complete']) {
        es.addEventListener(type, (e) => { lastId = e.lastEventId; refresh(JSON.parse(e.data).source); });
    }
}
let timer;
map.on('moveend', () => { clearTimeout(timer); timer = setTimeout(subscribe, 300); });
map.on('load', subscribe);
```

### Event ids, replay and `resync`

Every event carries an SSE `id`, numbered in order. The server keeps the last 256 events. A connection with `since=<id>`, or the `Last-Event-ID` header that `EventSource` sends when it reconnects on its own, first receives the retained events after that id, filtered by its viewport. Two extra event types frame this:

- **`ready`**: sent once the replay is done, with `id` set to the newest event so far (`{"last_event_id": 42}`). Record its `lastEventId`, so a later reconnect knows where to resume even if no update has matched your view yet.
- **`resync`**: some events can't be replayed, because they have aged out of the history, the server restarted, or the client fell too far behind. Reload the tiles of every source you show.

Viewport filtering happens per connection, before the cooldown below, so an aggregated event only accumulates changes that client can see.

### Cooldown / Throttle

If `cooldown_secs` is set in `[webhook]` config, SSE events are also throttled — events are accumulated per source during the cooldown window and sent as one aggregated notification when the window expires. This prevents flooding frontends during rapid database changes.

## Webhooks

tilefeed can send HTTP POST notifications to external URLs when tiles are updated. Configure under `[webhook]` in your config file (see [Configuration Reference](configuration.md#webhook)).

### Payload

The request body is the same JSON as SSE events (see above), including `areas` on `update_complete`. The SSE `id` and the `ready`/`resync` events are specific to the stream and are not sent to webhooks. The `Content-Type` header is `application/json`.

### HMAC Signing

When `secret` is configured, each request includes an `X-Tilefeed-Signature` header:

```
X-Tilefeed-Signature: sha256=<hex-encoded HMAC-SHA256 of request body>
```

Verify this server-side to authenticate that the webhook came from tilefeed.

### Cooldown

Set `cooldown_secs` to aggregate rapid-fire events. For example, `cooldown_secs = 300` batches all events per source over 5 minutes into a single webhook call with accumulated tile counts and zoom levels.

## External Tile Servers

You can also serve MBTiles files produced by tilefeed with external tools:

- **CDN (CloudFront, Cloudflare R2)** — upload via S3 or command backend and serve through CDN
- **Martin** — point [Martin](https://github.com/maplibre/martin) at the MBTiles file for hot-reload
- **tileserver-gl** — use [tileserver-gl](https://github.com/maptiler/tileserver-gl) for raster + vector serving
- **nginx** — use an nginx module or lightweight proxy to read tiles from SQLite directly
