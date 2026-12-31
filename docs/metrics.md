# Metrics

tilefeed exposes [Prometheus](https://prometheus.io/) metrics in the text exposition
format (version 0.0.4) covering tile serving, full generation, incremental updates,
webhook delivery, and artifact publishing.

Metrics are **enabled by default**.

## Where to scrape

Metrics are served in exactly one place: a dedicated listener when `[metrics] port`
configures one, the tile server otherwise.

| Command | `[metrics] port` unset | `[metrics] port` set |
|---------|------------------------|----------------------|
| `serve` | On the tile server, e.g. `http://127.0.0.1:3000/metrics` | Only on that port — **not** on the tile port |
| `watch`, `run` | Not exposed (no HTTP server runs) | On that port |
| `generate`, `inspect`, `validate`, `diff` | Not exposed (these commands exit immediately) | |

So setting a separate port genuinely takes the scrape endpoint off a public tile
port, rather than adding a second copy of it. If `[metrics] port` names the same
address the tile server already binds, the tile server serves it and no second
listener is started.

`watch` and `run` have no tile server of their own, so they need `[metrics] port`
set to expose anything.

## Configuration

```toml
[metrics]
enabled = true       # expose metrics at all (default: true)
path = "/metrics"    # path to serve them under (default: "/metrics")
host = "127.0.0.1"   # dedicated listener bind address (default: the [serve] host)
port = 9090          # dedicated listener port — required for `watch` and `run`
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | true | Expose metrics. Set `false` to turn the endpoint off entirely. |
| `path` | string | `"/metrics"` | Path the metrics are served under. A leading `/` is added if missing. |
| `host` | string | `[serve] host` | Bind address for the dedicated metrics listener. |
| `port` | int | — | Port for a dedicated metrics listener. Unset means metrics are served on the tile server instead. |

Prometheus scrape config:

```yaml
scrape_configs:
  - job_name: tilefeed
    static_configs:
      - targets: ["localhost:9090"]
```

## Metrics reference

### Process

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_build_info` | gauge | `version` | Always 1; carries the running version as a label |
| `tilefeed_uptime_seconds` | gauge | — | Seconds since the process started |
| `tilefeed_startup_info` | gauge | `command`, `generated` | Always 1; which command is running and whether it generated tiles at startup |
| `tilefeed_mbtiles_tiles_at_open` | gauge | `source` | Tiles in the source's MBTiles at startup. A snapshot — incremental updates do not move it |

### Tile serving

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_tile_requests_total` | counter | `source`, `result` | Tile requests. `result`: `hit`, `empty`, `not_modified`, `not_found`, `bad_request`, `error` |
| `tilefeed_tile_bytes_total` | counter | `source` | Bytes of tile data served |
| `tilefeed_tile_read_duration_seconds` | histogram | `source` | Time spent reading a tile out of MBTiles |
| `tilefeed_tiles_rendered_total` | counter | `source`, `result` | Tiles rendered from PostGIS on request ([`on_demand`](configuration.md#on-demand) sources). `result`: `stored`, `empty` (no features, or outside the source's bounds), `discarded` (an update landed mid-render, so the tile was served but not kept), `failure` |
| `tilefeed_tile_render_duration_seconds` | histogram | `source` | Time spent rendering a tile from PostGIS on request |
| `tilefeed_renders_in_flight` | gauge | `source` | On-demand renders running now (at most the source's `max_concurrent_renders`) |
| `tilefeed_tilejson_requests_total` | counter | `source`, `result` | TileJSON requests. `result`: `ok`, `not_found`, `bad_request` |
| `tilefeed_sse_clients` | gauge | — | SSE clients currently connected to `/events` |
| `tilefeed_sse_connections_total` | counter | — | SSE connections opened since start |
| `tilefeed_tile_cache_requests_total` | counter | `source`, `result` | Tile cache lookups. `result`: `hit`, `miss`, `expired` |
| `tilefeed_tile_cache_bytes` | gauge | — | Bytes held by the in-memory tile cache |
| `tilefeed_tile_cache_evictions_total` | counter | — | Tiles evicted to stay within `max_size_mb` |
| `tilefeed_tile_cache_invalidations_total` | counter | `source` | Cached tiles cleared because they changed (update or generation) |

`empty` is a 204: the tile is genuinely absent from the MBTiles (no features there),
which is normal and not an error.

`bad_request` is a malformed path — a tile URL without a `.pbf` extension, or a
single-segment request like `/favicon.ico` that reaches the TileJSON route.

Requests for a source that isn't configured, and malformed ones, are counted under
the fixed label `source="__unknown__"` rather than the name from the URL — otherwise a scanner
walking `/aaa/0/0/0.pbf`, `/aab/0/0/0.pbf`, … could grow the registry without bound.

### Full generation

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_generate_total` | counter | `source`, `result` | Generation runs. `result`: `success`, `failure` |
| `tilefeed_generate_duration_seconds` | histogram | `source` | Duration of a full generation |

### Memory builds

[Memory backend](memory-backend.md) builds (`memory` and `auto` sources), and
pre-builds of on-demand sources.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_memory_builds_total` | counter | `source`, `result` | Builds. `result`: `success`, `failure`, `over_budget` (the data didn't fit; a fallback may still have generated the source), `cancelled` |
| `tilefeed_memory_build_duration_seconds` | histogram | `source` | Duration of a build, loading and cutting |
| `tilefeed_memory_build_rows_total` | counter | `source` | Rows loaded into memory |
| `tilefeed_memory_build_peak_bytes` | gauge | `source` | The most memory the source's last build held |
| `tilefeed_memory_build_tiles_total` | counter | `source` | Tiles written by builds |
| `tilefeed_memory_features_dropped_total` | counter | `source` | Features left out to keep tiles within `max_tile_bytes` and `max_tile_features` |
| `tilefeed_memory_tiles_limited_total` | counter | `source`, `result` | Tiles over a limit. `result`: `reduced` (features were dropped to fit), `oversize` (still over, or at `max_zoom` where nothing is dropped, written as is) |
| `tilefeed_memory_builds_running` | gauge | — | Builds running now (at most `[memory] max_concurrent_builds`) |
| `tilefeed_memory_reserved_bytes` | gauge | — | Memory reserved by running builds from `[memory] memory_limit_mb` |
| `tilefeed_memory_build_path_total` | counter | `source`, `path` | Builds by the path they took: `memory` (all loaded at once), `chunked`, `per_tile` (see [`auto`](memory-backend.md#auto-in-memory-by-chunks-or-tile-by-tile)) |
| `tilefeed_memory_build_chunks_total` | counter | `source` | Chunks loaded and cut |
| `tilefeed_memory_build_switches_total` | counter | `source` | Loads that outgrew their estimate and the budget, after which the build re-planned |
| `tilefeed_memory_build_estimate_bytes` | gauge | `source` | The data's estimated size before the source's last build loaded it |
| `tilefeed_memory_build_jobs` | gauge | `source` | Tiles the source's build cuts or renders at once, as memory allows (see [Jobs and memory](memory-backend.md#jobs-and-memory)) |
| `tilefeed_memory_build_crashes` | gauge | `source` | Builds of the source's current definition that didn't finish (the process died, a build panicked, or stopped short of memory) since its last finished build or reset (see [Crashes and recovery](memory-backend.md#crashes-and-recovery)) |
| `tilefeed_memory_prebuild_disabled` | gauge | `source` | 1 while the source's pre-build is disabled after five crashes in a row and its tiles render on demand only |
| `tilefeed_memory_build_resumed_units_total` | counter | `source` | Zooms, chunks and tiles a build didn't redo because the work file an earlier attempt left had them |
| `tilefeed_memory_tile_panics_total` | counter | `source`, `outcome` | Tile jobs that panicked: `retried` (and then worked), `per_tile` (rendered from PostGIS on its own instead), `skipped` (left out) |
| `tilefeed_tile_request_panics_total` | counter | | Tile requests that panicked and were answered `500` |
| `tilefeed_tile_render_zoom_duration_seconds` | histogram | `zoom` | Time to render one tile from PostGIS (on-demand renders and incremental updates, every backend), by zoom |
| `tilefeed_low_zoom_flushes_total` | counter | `source` | Held-back low-zoom re-renders applied (`[updates] low_zoom_debounce_ms`) |

### Incremental updates

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_notifications_total` | counter | `result` | LISTEN/NOTIFY payloads. `result`: `routed`, `unknown_layer`, `invalid_payload`, `sync` ([syncs](configuration.md#syncs)) |
| `tilefeed_update_batches_total` | counter | `source` | Debounced batches applied |
| `tilefeed_tiles_written_total` | counter | `source` | Tiles written into MBTiles |
| `tilefeed_tiles_deleted_total` | counter | `source` | Tiles deleted (regenerated to empty, or for an on-demand source dropped to be rendered again) |
| `tilefeed_tile_encode_errors_total` | counter | `source` | Tiles that failed to regenerate |
| `tilefeed_update_errors_total` | counter | `source` | Update batches that failed |
| `tilefeed_update_duration_seconds` | histogram | `source` | Duration of an update batch |
| `tilefeed_listener_reconnects_total` | counter | — | PostgreSQL LISTEN/NOTIFY reconnection attempts |
| `tilefeed_reconnect_refreshes_total` | counter | `source`, `action` | Sources brought up to date after the listener reconnected ([After a lost connection](configuration.md#after-a-lost-connection)). `action`: `dropped` (on-demand), `regenerated`, `redrawn` (stored tiles rendered again) |
| `tilefeed_catchup_regenerating` | gauge | `source` | 1 while a source regenerates after the listener reconnected; its updates wait until the new tiles are in |
| `tilefeed_catchup_held_updates` | gauge | `source` | Notifications that regenerating source holds until then |
| `tilefeed_listen_channels` | gauge | — | Channels the listener LISTENs on (the distinct `channel`s of all sources) |

A rising `unknown_layer` count means a database trigger is passing a layer name that
no `[[sources.layers]]` declares — the notification is dropped and those tiles go
stale. `tilefeed_listener_reconnects_total` climbing means the database connection
keeps dropping. Notifications sent while it is down are lost, but each reconnect
brings every source up to date (`tilefeed_reconnect_refreshes_total`), so tiles
don't stay stale and no restart is needed; frequent reconnects cost a catch-up
each.

### Sources and the admin API

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_sources` | gauge | `origin` | Sources being served. `origin`: `config` (the config file), `admin` (the [admin API](admin-api.md)) |
| `tilefeed_source_pools` | gauge | — | Open connection pools of sources with their own `database` settings |
| `tilefeed_admin_requests_total` | counter | `endpoint`, `status` | Admin API requests. `endpoint`: `health`, `list`, `get`, `put`, `delete`, `other`, `any` (refused for a missing or wrong token); `status`: the HTTP status |

A source deleted through the admin API takes its `source`-labelled series with it.
No metric carries a password or connection string.

### Webhooks

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_webhook_requests_total` | counter | `result` | HTTP attempts. `result`: `success`, `http_error`, `transport_error` |
| `tilefeed_webhook_retries_total` | counter | — | Delivery retries |
| `tilefeed_webhook_failures_total` | counter | — | Deliveries abandoned after exhausting retries |
| `tilefeed_webhook_duration_seconds` | histogram | — | Duration of a single HTTP attempt |

### Publishing

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tilefeed_publish_total` | counter | `backend`, `result` | Artifact publishes. `backend`: `local`, `s3`, `mapbox`, `command` |
| `tilefeed_publish_duration_seconds` | histogram | `backend` | Duration of a publish |

## Example queries

Tile request rate by source:

```promql
sum by (source) (rate(tilefeed_tile_requests_total[5m]))
```

Share of requests served from cache validation (304s):

```promql
sum(rate(tilefeed_tile_requests_total{result="not_modified"}[5m]))
  / sum(rate(tilefeed_tile_requests_total[5m]))
```

95th percentile tile read latency:

```promql
histogram_quantile(0.95,
  sum by (le, source) (rate(tilefeed_tile_read_duration_seconds_bucket[5m])))
```

Incremental update throughput, in tiles per second:

```promql
sum by (source) (rate(tilefeed_tiles_written_total[5m]))
```

Notifications that never reached a source — usually a trigger/config name mismatch:

```promql
rate(tilefeed_notifications_total{result="unknown_layer"}[15m]) > 0
```

Bytes served per second:

```promql
sum by (source) (rate(tilefeed_tile_bytes_total[5m]))
```

## Alerting starters

```yaml
groups:
  - name: tilefeed
    rules:
      - alert: TilefeedUpdateFailures
        expr: rate(tilefeed_update_errors_total[10m]) > 0
        for: 10m
        annotations:
          summary: "Incremental tile updates are failing for {{ $labels.source }}"

      - alert: TilefeedListenerFlapping
        expr: rate(tilefeed_listener_reconnects_total[15m]) > 0
        for: 15m
        annotations:
          summary: "PostgreSQL LISTEN/NOTIFY connection keeps dropping — updates are being missed"

      - alert: TilefeedWebhookDeliveryFailing
        expr: rate(tilefeed_webhook_failures_total[15m]) > 0
        for: 15m
        annotations:
          summary: "Webhook deliveries are exhausting their retries"
```

## Notes

**Cardinality.** Label values are bounded by the config: source names, publish
backends, and a fixed set of result strings. Nothing is labelled by tile coordinate,
zoom, or client, and names taken from a URL are never used as labels, so the series
count stays proportional to the number of configured sources.

**Series that exist before anything happens.** Counters with known label sets —
reconnects, webhook results, notification routing results — are exported at `0` from
startup. A counter that first appears with the value 1 gives `rate()` nothing to
compare against, which would keep the alerts above silent on the very first failure
they were written to catch.

**Exposure.** The metrics route is deliberately left out of the tile server's CORS
layer, so a page in the operator's browser can't read it cross-origin even though the
tile API allows any origin by default. On a publicly bound tile server, prefer a
separate `[metrics] port` on an internal interface — or `enabled = false`. The
[update status](serving.md#update-status) at `GET /status` *is* on the tile port and
behind its CORS, naming every config source and when it changes; it follows
`[serve] preview` unless `[serve] status` is set, so set `status = false` on a public
server that shouldn't show that.

**Reserved paths.** `[metrics] path` may not be `/health`, `/events` or `/status`; the server
reports a config error at startup rather than letting the route collide.
