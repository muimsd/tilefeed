# Configuration Reference

tilefeed reads a TOML configuration file (default: `config.toml`). Every key outside `[[sources]]` can be overridden with an environment variable: `TILES_`, then the key, with `__` between a section and its keys (`TILES_DATABASE__PASSWORD` is `[database] password`, `TILES_SERVE__CACHE__MAX_SIZE_MB` is `[serve.cache] max_size_mb`, and a top-level key is `TILES_` and its name, e.g. `TILES_TIPPECANOE_BIN`). A variable takes precedence over the file. `TILES_` variables that name no key are ignored, except in `[memory]`, which refuses unknown keys.

## Environment Variables

```bash
export TILES_DATABASE__HOST=db.example.com
export TILES_DATABASE__PORT=5432
export TILES_DATABASE__USER=myuser
export TILES_DATABASE__PASSWORD=secret
export TILES_DATABASE__DBNAME=geodata
```

Values are taken as written and converted to the key's type (`"0123"` stays
`0123` for a string key). The list keys `[serve] cors_origins`, `[webhook] urls`
and `[publish] args` are comma-separated there, so an item can't contain a
comma (set such a list in the file):

```bash
export TILES_SERVE__CORS_ORIGINS=https://a.example,https://b.example
```

Keys inside `[[sources]]` (and their layers) can't be set from the environment.

Or keep only the password out of the file with `[database] password_env`,
which names the variable to read it from:

```toml
[database]
host = "db.example.com"
user = "myuser"
password_env = "GEODATA_PASSWORD"
```

You can also use a `.env` file in the project directory.

### The environment in /proc (Linux)

On Linux, any process running as the same user can read another one's
environment from `/proc/<pid>/environ`, whatever Yama's `ptrace_scope` says, as
long as that process is *dumpable*, which processes are by default. tilefeed
keeps its secrets out of reach in two ways.

**tilefeed itself is not dumpable.** First thing at startup, for every command
and before `.env` or the config is read, it calls `prctl(PR_SET_DUMPABLE, 0)`.
Its `/proc/<pid>/` files then belong to root, and processes of its user can no
longer read its environment, its open files, `io` or `exe`, attach a debugger or
profiler to it or read its memory. A crash leaves no core dump either, unless
`fs.suid_dumpable` is 2 (as systemd-coredump sets it), and then only root can
read it. `ps` and `top` still list it, with its command line and memory, and
signals (`kill`, `systemctl stop`, `docker stop`) work as before. If the call
fails, tilefeed logs a warning and runs as before. On macOS and Windows this
part does nothing.

**The programs it starts don't get its secrets.** Tippecanoe, ogr2ogr, `aws`, a
`[publish]` command and the `--version` checks are ordinary, dumpable
processes once they run, so tilefeed leaves these variables out of their
environment (on every OS):

- the admin token: `TILEFEED_ADMIN_TOKEN`, and `[admin] token_env` when it
  names another variable;
- every `password_env` variable: `[database]`'s, a source's,
  `[updates] listen_database`'s and an admin API definition's;
- with `[admin]` configured, every variable starting with its
  `password_env_prefix` (default `TILEFEED_PG_`), so a definition's password is
  left out before a PUT names it (an empty prefix leaves out nothing by
  itself);
- `TILES_DATABASE__PASSWORD`, `TILES_UPDATES__LISTEN_DATABASE__PASSWORD`,
  `TILES_WEBHOOK__SECRET` and `TILES_PUBLISH__MAPBOX_TOKEN`.

Everything else is passed on as before: `PATH`, `HOME`, `AWS_*` and other
credentials `aws` reads, and whatever a publish command uses. None of these
programs connects to PostgreSQL (Tippecanoe and ogr2ogr read the GeoJSON
tilefeed exported), so none needs a password.

What this doesn't protect against:

- **Root with `CAP_SYS_PTRACE`** (root on a host, as a rule; root in a
  container doesn't have it unless it is added) reads it all as before.
- **The config file and `.env`.** Anything that can read them reads the
  secrets written there.
- **What the programs tilefeed starts are given or read themselves.** Their
  `/proc` files are readable by processes of the same user while they run: the
  variables passed on, such as `AWS_*` (and the upload credentials the `aws` of
  a Mapbox publish is given), and anything a publish command reads or puts in
  its own environment.
- **Secrets in other variables.** A secret in a variable tilefeed doesn't
  read as one (one a publish command uses, say) is passed on.

To keep tilefeed dumpable, for a core dump or to attach a debugger or profiler,
set `TILEFEED_DUMPABLE=1` in its environment. It is read before `.env`, so a
`.env` file can't set it; tilefeed logs a warning when it is set. Any other
value (`0`, empty, unset) keeps the protection; one other than those is
ignored with a warning. It doesn't change what children get.

## Full Config Example

```toml
# Path to Tippecanoe binary (default: "tippecanoe", resolved via PATH)
# tippecanoe_bin = "/usr/local/bin/tippecanoe"

# Path to ogr2ogr binary (default: "ogr2ogr", resolved via PATH)
# ogr2ogr_bin = "/usr/local/bin/ogr2ogr"

[database]
host = "localhost"
port = 5432
user = "postgres"
password = "postgres"
dbname = "geodata"
pool_size = 4
sslmode = "prefer"  # disable | prefer | require | verify-ca | verify-full
# sslrootcert = "/etc/ssl/certs/db-ca.pem"  # required for verify-ca

[updates]
debounce_ms = 200
worker_concurrency = 8

[serve]
host = "0.0.0.0"
port = 3000
cors_origins = ["http://localhost:8080"]
max_age_secs = 300  # Cache-Control max-age for tiles; 0 sends no-cache
preview = true      # map of every source at / (default)
# status = true     # each source's update status at /status (default: as preview)
# public_url = "https://tiles.example.com"  # behind a proxy or CDN: the URL clients use

[serve.cache]
enabled = true
max_size_mb = 64
# ttl_secs = 3600

[metrics]
enabled = true
path = "/metrics"
# port = 9090  # dedicated metrics listener, required to scrape `watch` and `run`

[publish]
backend = "none" # none | local | s3 | mapbox | command
publish_on_generate = true
publish_on_update = true

# Source with multiple layers
[[sources]]
name = "basemap"
mbtiles_path = "./basemap.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "tippecanoe" # tippecanoe | gdal | native | memory | auto | on_demand

[sources.tippecanoe]
drop_densest_as_needed = true
no_tile_size_limit = true

[[sources.layers]]
name = "buildings"
schema = "public"
table = "buildings"
geometry_column = "geom"
id_column = "id"
srid = 4326
properties = ["name", "type", "height"]
filter = "type != 'demolished'"
simplify_tolerance = 0.00001
generate_label_points = true
label_point_method = "point_on_surface"  # or "centroid"; label_point_column uses your own
generate_boundary_lines = true

# Exclude heavy properties at low zooms
[[sources.layers.property_rules]]
below_zoom = 8
exclude = ["description", "metadata"]

[[sources.layers.property_rules]]
below_zoom = 5
exclude = ["type", "height"]

[[sources.layers]]
name = "roads"
table = "roads"
geometry_column = "geom"
id_column = "id"
srid = 4326
properties = ["name", "class"]
simplify_tolerance = 0.00001
min_zoom = 6   # only in tiles at zoom 6-14 (the source's max_zoom)
```

## Section Reference

### `[database]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `host` | string | yes | PostgreSQL host |
| `port` | int | yes | PostgreSQL port |
| `user` | string | yes | Database user |
| `password` | string | no | Database password. Unset (or `""`): none, for trust, peer or certificate authentication. Not with `password_env`. |
| `password_env` | string | no | Read the password from this environment variable instead, when the config is loaded (a missing variable is an error then). Setting both it and a non-empty `password` is an error, including a `password` from `TILES_DATABASE__PASSWORD`. Like the password, it isn't part of what a build's work file and crash journal are matched by. |
| `dbname` | string | yes | Database name |
| `pool_size` | int | no | Connection pool size |
| `sslmode` | string | no | TLS mode, libpq semantics: `"disable"`, `"prefer"` (default), `"require"`, `"verify-ca"`, `"verify-full"` |
| `sslrootcert` | string | no | PEM file with the CA certificate(s) to verify the server against. Required for `verify-ca`; for `verify-full` defaults to the bundled Mozilla (webpki) roots |
| `statement_timeout_ms` | int | no | `statement_timeout` of every connection, in milliseconds; `0` turns it off. Unset: the server's default (a role's `ALTER ROLE … SET statement_timeout`, say), except in [`[source_pools]`](#source_pools) pools, which use `query_timeout_secs`. |
| `application_name` | string | no | `application_name` of every connection (1–63 printable ASCII characters), as `pg_stat_activity` shows it |
| `jit` | bool | no | `true` keeps the server's JIT setting. Unset or `false` (default): every connection runs with `jit = off` (see [JIT](#jit)) |

`statement_timeout_ms` and `application_name` are sent when each connection
opens (`statement_timeout` as the startup option `-c statement_timeout=…`,
which some poolers such as PgBouncer reject unless configured to ignore it), on
every connection the process makes to that database: generation, updates,
on-demand renders and the LISTEN connection. A [source's
`database`](#sourcesdatabase) inherits them unless it sets its own, except
that `[database]`'s `statement_timeout_ms` never reaches [`[source_pools]`](#source_pools)
pools (renders and updates of sources with a `database`, and of admin
sources): only a source's own replaces their `query_timeout_secs`. Neither
key is part of what a build's work file and crash journal are matched by, so
`generate --resume` resumes after a change of either. libpq's own
`options` key is not read: these two keys are how to set them. For example, a
`generate` whose role's default timeout is too short for its large reads:

```toml
[database]
# ...
statement_timeout_ms = 600000          # 10 minutes, this process only
application_name = "tile-build-42"     # find its backends in pg_stat_activity
```

#### JIT

By default every connection tilefeed makes runs with PostgreSQL's JIT
compilation off: once connected, before its first query, each connection runs
`SET jit = off` (the pools for generation, renders and updates, source and admin
pools, memory backend loads, and the LISTEN connection), one round trip per new
connection. PostgreSQL decides to JIT-compile a query by its estimated cost, and a
low-zoom tile's query over a large table is estimated far past its thresholds
although it runs in a fraction of a second: on a million points, the zoom-0 tile
query took 1.5 s with JIT (PostgreSQL's default), 1.4 s of it compiling, and
0.13 s without. Tile queries are short and gain nothing from JIT.

`jit = true` runs no such statement and keeps the server's (or role's or
database's) setting. A [source's `database`](#sourcesdatabase) inherits
`[database]`'s `jit` unless it sets its own. It is not a startup option, so a
pooler that rejects unknown startup parameters (PgBouncer, RDS Proxy) connects as
before. Behind a pooler in transaction pooling mode, the `SET` applies to the
server connection it ran on, which other clients of the pooler may then use with
JIT off too (harmless: JIT only changes how fast a query runs), while tilefeed's
later queries may run on another one, with the server's setting; there, turn JIT
off for tilefeed's role instead (`ALTER ROLE … SET jit = off`).
PostgreSQL 10 and older have no `jit` setting; there the statement is skipped
(logged at debug level). `jit` isn't part of what a build's work file and crash
journal are matched by.

`sslmode` applies to both the connection pool and the LISTEN/NOTIFY connection:

- `disable` — never use TLS.
- `prefer` — use TLS when the server offers it, otherwise fall back to plaintext. The certificate is not verified. This is the default, so configs written before `sslmode` existed keep working. Unlike libpq, a TLS handshake that *fails* (for example a server that only speaks TLS 1.0/1.1) is an error, not a plaintext retry; set `disable` for such servers.
- `require` — TLS is mandatory; the certificate is not verified (as in libpq, setting `sslrootcert` upgrades this to `verify-ca`).
- `verify-ca` — TLS is mandatory and the certificate chain must validate against `sslrootcert`; the hostname is not checked. `sslrootcert` is required: against the public roots, a chain-only check would accept any publicly trusted certificate.
- `verify-full` — the certificate chain must validate (against `sslrootcert`, or the bundled public roots when unset) and match `host`.

A `host` starting with `/` is a Unix-socket directory. PostgreSQL has no TLS over Unix sockets, so `sslmode` is ignored there, as in libpq.

Managed providers (Supabase, Neon, RDS with `rds.force_ssl`, Cloud SQL, Crunchy Bridge) need at least `require`; prefer `verify-full` with the provider's CA bundle in `sslrootcert`.

```toml
[database]
host = "db.example.com"
port = 5432
user = "tiles"
password = "secret"
dbname = "geodata"
sslmode = "verify-full"
sslrootcert = "/etc/ssl/certs/provider-ca.pem"
```

### `[updates]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `debounce_ms` | int | 200 | Debounce window for batching notifications |
| `channel` | string | `tile_update` | NOTIFY channel to LISTEN on. Instances sharing a database each use their own, passed as the third argument of `notify_tile_update` (`'layer', '', 'my_channel'`). Lowercase letters, digits and `_`. |
| `worker_concurrency` | int | 8 | Max concurrent tile regeneration workers |
| `listen` | bool | true | `false`: don't LISTEN for notifications. `serve` serves the MBTiles as they are and something else (a scheduled `generate`) keeps them fresh. `watch` refuses to start, unless a source has `watch_files`. |
| `file_poll_secs` | int | 5 | How often [`watch_files`](#watching-source-files) are checked for changes |
| `listen_database` | table | `[database]` | The database to LISTEN on, when it isn't `[database]`: the keys of a [source `database`](#sourcesdatabase), each defaulting to `[database]`'s. One connection LISTENs on every source's channel. |
| `low_zoom_max` | int | 4 | [`memory`](memory-backend.md#live-updates) sources re-render zooms up to this one at most once per `low_zoom_debounce_ms` |
| `low_zoom_debounce_ms` | int | 2000 | How long those low-zoom re-renders collect changes before they run. `0` re-renders them with every batch. |

#### Notifications

Each notification names a layer and a row. `sql/setup_notify.sql` sends JSON:

```json
{"layer": "parks", "id": 42, "op": "update",
 "old_bounds": {"min_lon": 2.3, "min_lat": 48.8, "max_lon": 2.4, "max_lat": 48.9}}
```

`id` is a number for an integer id column (or a domain over one) and a
string for any other type (`"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"`), the
id's [key](#feature-ids), or `null`; it is looked up as the layer's id column
needs ([Feature ids](#feature-ids)). `old_bounds`, on
updates and deletes, is where the row was, which is redrawn (or cleared) too.
A plain `layer:id` payload works as well, the id being everything after the
first `:`.

#### Syncs

A sync tells you when tilefeed has applied everything announced before it.
Send `{"sync": "<token>"}` on a channel, on the database tilefeed LISTENs on
(`[updates] listen_database`, else `[database]`), where your writes notify.
The token is 1 to 128 ASCII letters, digits, `-`, `_`, `.` or `:`:

```sql
SELECT pg_notify('tile_update', '{"sync": "deploy-2026-12-31"}');
```

Every source on that channel reaches it once each notification it heard
before the sync is drawn into its tiles, or given up on. Until then the sync
waits behind a failed batch's retries and a catch-up after a lost
connection. A `memory` source applies the low zooms it holds back at once
for it (`low_zoom_debounce_ms`), rather than at their due time. The source's
[status](serving.md#update-status) then shows it as `last_sync`:

```json
"last_sync": {"token": "deploy-2026-12-31", "at": "2026-12-31T10:00:00.412Z", "complete": true}
```

`complete` is `true` when nothing is known to be missing from what this
process applied to the source's tiles since it opened them: no update given
up on, no tile that failed to render (it keeps its old contents), no
catch-up after a lost connection (a redraw doesn't draw rows added where
the file has no tile yet), and no `watch_files` regeneration swapped in
while updates kept landing. It is `false` too when the source's tiles were
replaced (a PUT of another file) between the sync and reaching it. Once
`false`, it stays `false` until the tiles are opened again (a new file, or a
restart).

PostgreSQL delivers notifications in commit order, so a sync sent after a
transaction commits comes after that transaction's notifications: once the
sync is reached with `complete: true`, every change committed before it that
this process heard is in the tiles. What it can't know is what happened
before it listened: changes made while no tilefeed listened (it was
stopped, or the file was built elsewhere and then PUT), or between a
generation reading the database and the listener's first LISTEN. That is
for whoever opened the tiles to know. If the file was complete when this
process started listening for its edits (you built it from a snapshot and
replayed what changed since, say, or another process handed it over), then
a sync reached `complete` makes it complete up to the sync. To hand such a
file over at a restart:

1. Note what you will compare later, such as a change counter that every
   write moves in its own transaction.
2. Then send a sync with a token of your own, and wait until every source
   you care about shows it in `last_sync` with `complete: true`.
3. The file holds every change committed before step 1. The next process
   can serve it as it is if the counter hasn't moved by the time its own
   listener LISTENs on the channel.

A sync is not a notification for any layer: it doesn't count in
`pending_updates`, doesn't move `last_change_at` and doesn't draw anything.
A source added after the sync was sent never reaches it. A payload with a
`layer` is an update even if it has a `sync` key (a trigger sending a row
with a `sync` column). One without a `layer` whose `sync` token isn't valid
is logged and counted as `invalid_payload`.

#### Shutting down

On SIGTERM or Ctrl+C, `serve` and `watch` stop listening, and each source
applies what was already heard: the notifications its connection had
received, those in its queue, a failed batch's retry, and the low zooms a
`memory` source holds back. Those are applied at once. `serve` and `watch`
wait up to 8 seconds for them, and past that they log a warning and exit
without the rest. Anything not yet received from the server is lost, as for
any listener that stops. A catch-up still owed after a lost connection is
redone at the next start (a config source's). A second signal exits at
once.

#### After a lost connection

PostgreSQL doesn't keep notifications for a listener that isn't connected, so
whatever is written while the LISTEN connection is down (a database restart, a
failover, a dropped network) is announced to nobody. The listener reconnects
with backoff (2, 4, 8, 16, 32, then 60 s; a connection that stayed up 60 s
starts it over, so the next loss is retried after 2 s again), and an attempt
that gets no answer gives up after 10 s and counts as failed. Once it LISTENs
on every channel again it brings each source up to date, since nothing says
what changed in the gap:

- **On-demand sources** drop every tile they rendered, from the render cache
  file and the [tile cache](serving.md#tile-cache), at once and without a
  query, so it works against a database that has only just come back. Tiles
  render afresh on their next request. A running
  [pre-build](memory-backend.md) writes nothing more and starts over. Then
  `bounds` widens to the data's current extent (rows added outside it would
  otherwise never render) in the background, two sources at a time and once
  per source (a newer reconnect replaces a widening still running), tried 5
  times with backoff; if it grew, the tile cache is cleared again and
  clients get another `update_complete` without `areas`.
- **Sources tilefeed generates** (the config file's) are generated again with
  their own backend into a scratch file beside the MBTiles
  (`<mbtiles_path>.catchup`) and swapped into the open file in one
  transaction, as a [`watch_files`](#watching-source-files) change does.
  Tiles are served from the current file meanwhile, unchanged: the source's
  notifications wait until the new tiles are in (each row and old place
  once), and are then applied over them, 1,000 at a time. A batch of them
  that still fails after the usual retries isn't dropped: the source catches
  up again, reading those rows from the database. So a change made during
  the regeneration is never lost to it. The catch-up is published
  (`publish_on_generate`) and announced (`generate_complete`) once those
  updates are in. While updates wait, the log says
  so every 30 seconds, and `tilefeed_catchup_regenerating` and
  `tilefeed_catchup_held_updates` show it. Other sources' updates never wait
  for it. One source regenerates at a time (`memory` and `auto` builds also
  wait for `[memory]`'s slots and budget); a source waiting for its turn keeps
  applying its updates, and takes the turn only when it has nothing else to
  do. If a `watch_files` regeneration replaced the file meanwhile, nothing is
  swapped in: when that one started reading the database after the
  reconnect, it already brought the source up to date; otherwise the source
  regenerates again. Rows let go (below), and a catch-up that starts over
  (a retry, held updates given up on), move that point to the moment they
  happened: only a `watch_files` regeneration that started reading after
  them counts. It also regenerates again, after any source already
  waiting, if the listener reconnected again, or if more than 10,000 distinct
  rows changed meanwhile (too many to hold: they are let go, and the next
  regeneration, which reads them from the database, holds twice as many, up
  to 160,000). A regeneration that fails is retried with backoff, and after
  3 failures (Tippecanoe missing under `serve --skip-generate`, say) the
  source is redrawn as below instead, until the next reconnect tries
  regenerating again. A shutdown stops a regeneration at once (Tippecanoe and
  ogr2ogr are killed, a `memory` build is cancelled) and applies the updates
  it held to the served file; what it left is removed at the next start. A
  `memory` build killed in the scratch file (out of memory, say) keeps its
  crash journal, so the next attempt steps down as a startup generation
  would.

  Two tilefeed processes serving the same config use the same scratch file;
  a lock beside it (`.catchup.lock`) keeps one from removing or generating
  into it while the other does, and the second tries again 30 seconds later.

  While a source catches up, `<mbtiles_path>.pending-catchup` is beside its
  MBTiles, until every held update is applied. A tilefeed stopped or killed before the catch-up ends leaves it,
  and the next start catches the source up as soon as it LISTENs, also under
  `serve --skip-generate` and `watch`, which don't generate at startup. A
  startup generation removes it.
- **Admin sources serving a file** (which tilefeed never generates) have every
  stored tile rendered again through the incremental update path, 64 at a time
  with updates applied in between. A row added during the gap where the file
  has no tile at all is drawn with that row's next change. Rows of the file
  that aren't tiles of the source's zooms are passed over (the log counts
  them), a page that keeps failing is passed over after 3 retries, and a
  redraw that can't list the stored tiles is started over later. A page
  rendered for a definition replaced meanwhile is never written: the new
  definition catches up itself.

The order makes it safe: LISTEN first, then the catch-up, so a change committed
after the reconnect is either seen by the catch-up or announced and applied
after it. Sources added through the admin API while nothing listened catch up
too. So does the first connection, when an attempt before it failed. When none
did, an on-demand source that rendered tiles before it drops those, from the
render cache and the tile cache, since nothing listened while they were drawn,
and a render still running then doesn't store its tile (a request after it renders afresh rather than share it); it sends SSE clients and
webhooks an `update_complete` without `areas` if it rendered anything. A
[pre-build](memory-backend.md#pre-building-an-on-demand-source) that ran
before it (a `watch_files` regeneration's, an admin reset's or definition's)
read the tables then too: the tiles it copied are dropped the same way, one
still running writes nothing more, and either starts over. Only those: tiles
it didn't draw (an earlier run's, under `serve --skip-generate`) stay, and
nothing else catches up. A source added on a channel already LISTENed on
read nothing before it, so nothing of it is dropped. An admin on-demand
source moved to another channel starts on a fresh render cache, so the same
holds there for what it renders until the listener LISTENs on the new
channel. A stopped pre-build that an admin reset started starts again as a
reset. Past 10,000 such tiles, the source catches up
as after a reconnect instead. When a source is done, `tilefeed_reconnect_refreshes_total` counts it and
SSE clients and webhooks get an `update_complete` without `areas` (every
viewport receives it), or a `generate_complete` for a regeneration.

### `[serve]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `host` | string | `"127.0.0.1"` | HTTP server bind address |
| `port` | int | 3000 | HTTP server port |
| `cors_origins` | string[] | `["*"]` | Allowed CORS origins. Omit or empty for wildcard. |
| `max_age_secs` | int | 300 | `Cache-Control: max-age` for tiles. `0` sends `no-cache` (clients revalidate with the ETag). |
| `public_url` | string | unset | The address clients reach the server at, e.g. `https://tiles.example.com` behind a proxy or CDN, used for the tile URLs in TileJSON. Unset, they come from the request's `Host` header, with `https` when the proxy sends `X-Forwarded-Proto: https`. |
| `preview` | bool | true | Serve a [map preview](serving.md#map-preview) of every source at `/`. `false` makes `/` return 404. |
| `status` | bool | as `preview` | Serve the config file's sources' [update status](serving.md#update-status) at `/status`. `false` makes `/status` return 404. Unset, it follows `preview`, which lists the same source names: `preview = false` turns it off too. |
| `max_concurrent_renders` | int | 64 | On-demand renders running at once, over every source. Each source has its own cap too (`max_concurrent_renders` in `[[sources]]`). |

### `[serve.cache]`

In-memory tile cache for `serve`. Tiles are cleared from it as incremental updates and full generations rewrite them. See [Tile cache](serving.md#tile-cache).

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | true | Cache tiles in memory |
| `max_size_mb` | int | 64 | Size budget; least recently used tiles are evicted beyond it. `0` disables the cache. |
| `ttl_secs` | int | unset | Expire cached tiles after this many seconds even if unchanged (for MBTiles written by another process) |

### `[metrics]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | true | Expose Prometheus metrics |
| `path` | string | `"/metrics"` | Path the metrics are served under |
| `host` | string | `[serve]` host | Bind address for the dedicated metrics listener |
| `port` | int | — | Port for a dedicated metrics listener. Required to scrape `watch` and `run`, which have no tile server; when set for `serve`, metrics move off the tile port to this one. |

See [Metrics](metrics.md) for the full metric reference.

### `[publish]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `backend` | string | `"none"` | `none`, `local`, `s3`, `mapbox`, `command` |
| `destination` | string | — | File path (local) or S3 URI (s3) |
| `command` | string | — | Shell command (command backend) |
| `args` | string[] | — | Extra args for command backend |
| `mapbox_tileset_id` | string | — | `username.tileset` for Mapbox uploads |
| `mapbox_token` | string | — | Mapbox secret token with `uploads:write` |
| `publish_on_generate` | bool | true | Publish after full generation |
| `publish_on_update` | bool | true | Publish after incremental updates |

### `[[sources]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Source identifier |
| `mbtiles_path` | string | yes | Output MBTiles file path |
| `min_zoom` | int | yes | Minimum zoom level |
| `max_zoom` | int | yes | Maximum zoom level |
| `generation_backend` | string | no | `"tippecanoe"` (default), `"gdal"`, `"native"`, `"memory"` (read the data once and cut every tile in memory, see [Memory backend](memory-backend.md)), `"auto"` (in memory when the data fits the budget, by chunks or tile by tile when it doesn't; recommended, see [`auto`](memory-backend.md#auto-in-memory-by-chunks-or-tile-by-tile)), or `"on_demand"` (render tiles when requested, see [On demand](#on-demand)) |
| `watch_files` | list of paths | no | Files or directories the source's data is read from, e.g. a GeoPackage behind OGR_FDW. A change regenerates the source; see [Watching source files](#watching-source-files) |
| `database` | table | no | The source's own database connection; see [`[sources.database]`](#sourcesdatabase). Unset: `[database]`. |
| `channel` | string | no | The NOTIFY channel this source's updates arrive on (default `[updates] channel`). Same rules as `[updates] channel`. Sources on different channels may use the same layer names. |
| `max_concurrent_renders` | int | no | On-demand renders of this source running at once (default: its connection pool's size: `[source_pools] max_size` for a source with its own `database` or from the admin API, else `[database] pool_size`). |

### `[sources.database]`

A source's own connection settings. Every key left out comes from `[database]`.

| Field | Type | Description |
|-------|------|-------------|
| `host`, `port`, `dbname`, `user`, `sslmode`, `sslrootcert`, `statement_timeout_ms`, `application_name`, `jit` | | As in `[database]` |
| `password` | string | The password. Not with `password_env`. |
| `password_env` | string | Read the password from this environment variable instead (for admin API definitions it must start with `[admin] password_env_prefix`) |

A `generate` (and `run` or `serve` when they generate) whose every source has
its own `database` never connects through `[database]`, so a job file for a
separate builder can leave `[database]`'s password out and give each source
`password_env`.

With neither `password` nor `password_env`, `[database]`'s password is used only
when `host`, `port`, `user`, `sslmode` and `sslrootcert` are all `[database]`'s; otherwise none is sent
(trust, peer or certificate authentication). Sources with identical settings share
one connection pool, sized and timed by `[source_pools]` (the source's own
`statement_timeout_ms`, not one inherited from `[database]`, replaces its
`query_timeout_secs` as the statement timeout). Passwords are never
logged or shown.

```toml
[[sources]]
name = "tenant_a"
# ...
[sources.database]
user = "tenant_a"
password_env = "TENANT_A_PG_PASSWORD"
```

### `[source_pools]`

Connection pools of sources that have a `database` (from the config file or the [admin API](admin-api.md)).

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_size` | int | 2 | Connections per pool. Pools open no connection until first used. |
| `idle_timeout_secs` | int | 300 | Close connections unused for this long |
| `connect_timeout_secs` | int | 5 | Give up connecting after this long |
| `query_timeout_secs` | int | 30 | `statement_timeout` of every statement (unless the source's own `database` sets `statement_timeout_ms`), the longest wait for a free connection, and the longest on-demand render. A config source's full generation uses a pool of its own without it. |

### `[admin]`

Turns on the [admin API](admin-api.md) of `serve`, which adds, replaces and removes sources at runtime. Off when absent.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `bind` | string | required | `host:port`, or a Unix socket path (`/run/tilefeed/admin.sock`, or `unix:` followed by a path) |
| `token_env` | string | `TILEFEED_ADMIN_TOKEN` | Environment variable holding the bearer token (16 characters or more). `serve` won't start without it. |
| `cache_dir` | string | required | Directory for admin sources' MBTiles files: on-demand render caches and pre-build work files, and without `files_dir` the files sources serve. Not to be shared by two running processes. |
| `files_dir` | string | none | Directory of the MBTiles files that admin sources serving a file (any backend but `on_demand`) name in `mbtiles_path`, which is then relative to it instead of `cache_dir`. Must exist when `serve` starts (it isn't created). tilefeed never deletes or empties anything in it, so it can outlive the process and be shared with another process serving the same files. |
| `password_env_prefix` | string | `TILEFEED_PG_` | Required prefix of `password_env` in admin API definitions |

### `[[sources.layers]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Layer name (must match trigger argument) |
| `schema` | string | no | Database schema (default: `"public"`) |
| `table` | string | yes | Source table name |
| `geometry_column` | string | no | Geometry column (default: `"geom"`) |
| `id_column` | string | no | Feature ID column (default `"id"`), of any type. A `smallint`, `integer` or `bigint` id (or a domain over one) is the MVT feature id itself; any other (uuid, text, numeric, …) gets a 53-bit hash of its text. See [Feature ids](#feature-ids) |
| `srid` | int | no | SRID of geometries stored without one (SRID 0, as `shp2pgsql` without `-s` or an OGR_FDW source with no recognized projection leaves them). Geometries with an SRID are always transformed from their own, whatever this says. Pass the same value as the trigger's second argument (see `sql/setup_notify.sql`). `tilefeed validate` reports SRID-0 geometries on a layer without it |
| `properties` | string[] | no | Properties to include in tiles. Omit it to include every column except geometry and geography columns |
| `filter` | string | no | SQL WHERE clause to filter features |
| `simplify_tolerance` | float | no | Douglas-Peucker tolerance in degrees (scaled per zoom) |
| `generate_label_points` | bool | no | Generate `{name}_labels` point layer (see derived-layers.md) |
| `label_point_method` | string | no | `point_on_surface` (default) or `centroid` |
| `label_point_column` | string | no | Use this existing point column as the label point; overrides `label_point_method` |
| `generate_boundary_lines` | bool | no | Generate `{name}_boundary` polyline layer |
| `min_zoom` | int | no | Lowest zoom the layer appears at (default: the source's `min_zoom`) |
| `max_zoom` | int | no | Highest zoom the layer appears at (default: the source's `max_zoom`) |
| `drop_rate` | float | no | Native encoding: points thin out below the base zoom at this rate, as Tippecanoe's `-r` (default: `[sources.tippecanoe] drop_rate`, else 2.5). `1` or `0` keeps every point, as `gdal` sources always do. See [Low-zoom thinning](#low-zoom-thinning) |
| `reduce_low_zooms` | bool | no | Native encoding: below the base zoom, drop lines and polygons under one tile unit and simplify the rest to tile resolution (default: `true`) |

#### Per-layer zoom range

`min_zoom` and `max_zoom` restrict a layer to part of its source's zoom range —
for example, building footprints only from zoom 13, or a country-outline layer only
up to zoom 6. Either may be set alone; the other defaults to the source's bound.
Derived layers (`{name}_labels`, `{name}_boundary`) follow their parent's range.

```toml
[[sources]]
name = "basemap"
mbtiles_path = "./basemap.mbtiles"
min_zoom = 0
max_zoom = 14

[[sources.layers]]
name = "countries"
table = "countries"
max_zoom = 6          # zoom 0-6

[[sources.layers]]
name = "buildings"
table = "buildings"
min_zoom = 13         # zoom 13-14
generate_label_points = true   # buildings_labels: also zoom 13-14
```

The range must lie inside the source's: `tilefeed` refuses to start when
`min_zoom > max_zoom` or when either is outside the source's `min_zoom..=max_zoom`,
naming the layer.

Like any change to a layer's config, changing its zoom range needs a full
`generate`. Incremental updates only rewrite tiles inside the layer's current
range, so tiles built under the old range keep their old content at zooms the
layer no longer covers.

All generation backends honour it:

| Backend | How |
|---------|-----|
| `tippecanoe` | Each exported feature carries Tippecanoe's `"tippecanoe": {"minzoom": …, "maxzoom": …}` object, with only the bounds the layer sets (so `min_zoom` alone doesn't cap the layer under `--extend-zooms-if-still-dropping`) |
| `gdal` | `ogr2ogr` is given the layer creation options `-lco MINZOOM=… -lco MAXZOOM=…` |
| `native` | The layer is not queried or encoded for tiles outside its range |

Incremental updates only re-encode tiles inside the changed layer's range, and a
re-encoded tile only contains the layers whose range covers its zoom. The TileJSON
endpoint reports each layer's range as `minzoom`/`maxzoom` in `vector_layers`.

#### Feature ids

Every feature in a tile has an MVT id, taken from the layer's `id_column`,
which may be of any type:

- **`smallint`, `integer`, `bigint`** (and domains over them, or over such a
  domain, at any depth): the id is the value, exactly as in every earlier
  version (a negative one as its 64-bit two's complement).
- **Any other type** (uuid, text, varchar, numeric, …): the id is the low 53
  bits of `hashtextextended(key, 0)` of the id's key (below), computed in
  PostgreSQL, so every
  backend (native, memory, on demand, Tippecanoe and GDAL through the
  GeoJSON export), every update and every PostgreSQL version give a row the
  same id, and a client that keeps ids in a double (JavaScript, MapLibre's
  `feature-state`) sees them exactly. Two different ids can share a hash:
  among n rows the chance that any two do is about n²/2⁵⁴, one in 18,000 for a
  million rows. MVT ids are only hints for clients, so such a pair is drawn
  correctly, with its own geometry and properties; it would only share
  feature state in a client that keys state by id. Use a property (or
  `promoteId`) when a client must tell every feature apart for certain.
  Point thinning uses the same hash, so it is unchanged by the id type.

An id's **key** is its text, the same in every session, so that a
notification written under one session's settings finds its row in
tilefeed's, and the hash doesn't change with them:

| Type (or a domain over it) | Key | Example |
|---|---|---|
| `date`, `timestamp` | `to_jsonb(id) #>> '{}'`: ISO 8601, whatever the `DateStyle` | `2024-02-03`, `2024-02-03T04:05:06.5` |
| `timestamptz` | `to_jsonb(id AT TIME ZONE 'UTC') #>> '{}'`: at UTC, without an offset, whatever the `TimeZone` | `2024-02-03T04:05:06.5` |
| any other | `id::text` | `a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11`, `1.50`, `04:05:06.5` |

Only these types have a key the same in every session: `smallint`,
`integer`, `bigint`, `uuid`, `text`, `varchar`, `char`, `numeric`, `date`,
`timestamp`, `timestamptz`, `time`, `timetz`, `boolean`, `oid`, `name`,
`inet`, `cidr`, `macaddr` and `macaddr8` (PostgreSQL's own, in
`pg_catalog`: a type of the same name in another schema isn't one of them),
enums, and the `citext` extension's type, and domains over them. Any other
id type still works, hashed from its text, but that text may change with
the session's settings: an update written by a session with other settings
than tilefeed's may miss its row, and the MVT ids may change with
tilefeed's settings. `tilefeed validate` reports such an id column and why,
as an issue (it fails, with exit code 1):

- `real`, `double precision` (`extra_float_digits`), `interval`
  (`IntervalStyle`), `money` (`lc_monetary`), `bytea` (`bytea_output`);
- arrays, ranges, multiranges and composite types, whose text follows their
  elements' (a `date[]` follows `DateStyle`, a `tstzrange` the `TimeZone`, a
  composite with a `float8` field `extra_float_digits`);
- `regclass`, `regtype` and the other `reg*` types (`search_path`);
- types without `=` (`point`, `polygon`), whose rows an update finds by
  comparing every row's text, which no index answers.

Any other type (`geometry`, `jsonb`, an extension's type, …), which
tilefeed doesn't know to keep its text, gets a warning, which doesn't fail
`validate`.

Use an integer, uuid or text id instead.

A row whose id is NULL is drawn with id 0, as before. It can't be looked up
by id, so its insert or update is drawn when its tiles are redrawn for
another reason (a neighbour's change, a regeneration); its delete, and a
move away, clear its old place, since the notification carries the old
bounds. Rows sharing an id are each drawn, and a notification of that id
redraws every one of them where it is now.

Incremental updates find a changed row by the id its notification gives:

- An integer column is looked up as before, `id = ANY($1::bigint[])`; an id
  that isn't an integer is ignored, with a warning.
- Any other type is compared in the column's own type (each id text cast to
  it, as `format_type` names it with the column's modifier), so the
  column's index is used and another spelling of the same value finds the
  row: an upper-case uuid, or `1.5` for a numeric `1.50`. A `timestamptz`
  id is read at UTC, unless it ends in an offset (`2024-02-03 04:05:06+05:30`,
  `…Z`). An id the type
  rejects (a malformed uuid, or one a domain's `CHECK` refuses) is ignored
  with a warning, without holding up the rest of its batch; whether it does
  is decided by casting each id alone. Any other error of the lookup (a
  `filter` dividing by zero on the changed row) fails the batch, which is
  retried, as for integer ids. A type without an `=`
  operator (`json`) is compared as text, which no index answers.

The notify function of [`sql/setup_notify.sql`](../sql/setup_notify.sql)
sends an integer id as a JSON number, unchanged (a domain over an integer
too, through domains over domains: an earlier tilefeed reads it as it always
did), and any other as a JSON string of its key, which survives quotes,
backslashes and any Unicode. A
table whose id isn't an integer needs this version of the function: the one
before kept the id in a `BIGINT` and failed every write of such a row
(`tilefeed validate` reports a trigger running it). The id text counts
towards PostgreSQL's 8000-byte limit on a notification's payload, so a write
with a text id of several kilobytes fails in the trigger.

A build's work file records the kind of ids each layer was drawn with, so
`generate --resume` never mixes them: after an id column changes between an
integer and another type, it starts over.

### `[[sources.layers.property_rules]]`

| Field | Type | Description |
|-------|------|-------------|
| `below_zoom` | int | Zoom threshold |
| `exclude` | string[] | Properties to exclude below this zoom |

### `[webhook]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `urls` | string[] | `[]` | Webhook endpoint URLs to receive HTTP POST notifications |
| `secret` | string | — | HMAC-SHA256 signing secret. When set, requests include `X-Tilefeed-Signature: sha256=...` header |
| `cooldown_secs` | int | — | Trailing-edge throttle window in seconds. Events are accumulated per source and sent as one aggregated notification when the window expires. Also applies to SSE. |
| `timeout_ms` | int | 5000 | HTTP request timeout per webhook call |
| `retry_count` | int | 2 | Number of retries with exponential backoff on failure |
| `on_generate` | bool | true | Send webhook after full generation completes |
| `on_update` | bool | true | Send webhook after incremental tile updates |

Example:

```toml
[webhook]
urls = ["https://example.com/hooks/tilefeed"]
secret = "my-signing-secret"
cooldown_secs = 300  # aggregate events for 5 minutes
on_generate = true
on_update = true
```

The webhook payload is a JSON object with an `event` field (`"generate_complete"` or `"update_complete"`). The `update_complete` payload includes `max_zoom` so frontends can invalidate overzoomed tile views (tiles rendered beyond the source's max zoom level).

### `[sources.tippecanoe]`

See [Tippecanoe Settings](tippecanoe.md).

### `[sources.memory]`

Settings of the [memory backend](memory-backend.md) (`memory` and `auto`
sources), and of pre-building an on-demand source.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `memory_limit_mb` | int | 1024 | The most memory this source's build may hold |
| `fallback` | string | `"fail"` | `generation_backend = "memory"` only. When the data doesn't fit: `"fail"`, `"native"` or `"tippecanoe"` (`auto` builds by chunks or tile by tile instead) |
| `bounds` | `[w, s, e, n]` | data extent | Only load and cut features intersecting this box (degrees) |
| `buffer` | int | `[sources.tippecanoe] buffer`, else 5 | Pixels (of a 256-pixel tile) of geometry kept around each tile when clipping, at most 128 |
| `max_tile_bytes` | int | 500000 | Below `max_zoom`, the most bytes (gzipped) of a tile before features are dropped |
| `max_tile_features` | int | 200000 | Below `max_zoom`, the most features of a tile before features are dropped |
| `tiny_polygons` | string | `"drop"` | Polygons under one tile unit at reduced zooms: `"drop"`, or `"accumulate"` into unit squares |
| `prebuild_max_zoom` | int | unset | `on_demand` sources only: [pre-build](memory-backend.md#pre-building-an-on-demand-source) zooms `min_zoom` to this one (in memory, by chunks or tile by tile, as `auto` builds), deeper ones render on demand |

### `[memory]`

Limits shared by every memory build of the process (`memory` and `auto`
sources, and pre-builds).

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_concurrent_builds` | int | 1 | Builds running at once; others wait |
| `memory_limit_mb` | int | 4096 | Memory all running builds may hold together |
| `threads` | int | CPU cores | Threads cutting tiles: the most tiles a build cuts at once. Fewer run when memory is short (see [Jobs and memory](memory-backend.md#jobs-and-memory)) |
| `crash_backoff_secs` | int | 5 | Wait before a build that follows a crash, doubling with each crash in a row, at most 600 s; 0 for none (see [Crashes and recovery](memory-backend.md#crashes-and-recovery)) |

## Generation Backends

### Tippecanoe (default)

Requires the [Tippecanoe](https://github.com/felt/tippecanoe) binary. Exports PostGIS layers as GeoJSON, pipes through Tippecanoe, and produces optimized MBTiles. Best for production with large datasets.

### GDAL

Requires `ogr2ogr` from [GDAL](https://gdal.org/). Exports via OGR and converts to MBTiles. Useful when Tippecanoe isn't available.

### Native

No external dependencies. Uses tilefeed's built-in Rust MVT encoder to generate tiles directly from PostGIS queries. Supports geometry simplification and derived layers. Best for development or environments where installing external tools is impractical.

Generation only visits tiles that can hold data: it computes the data extent (`ST_Extent` of every layer, in EPSG:4326), queries every tile inside it at `min_zoom`, and then descends only into the children of tiles that had features. Tile queries run concurrently, up to `pool_size`. A layer whose `min_zoom` is deeper than the source's isn't encoded above it, so at those zooms a cheap `EXISTS` check decides whether a tile still needs descending into.

```toml
[[sources]]
name = "parks"
mbtiles_path = "./parks.mbtiles"
min_zoom = 0
max_zoom = 8
generation_backend = "native"
```

#### Low-zoom thinning

Native tiles thin out below the **base zoom** the way Tippecanoe's defaults do, so a
low-zoom tile doesn't carry every feature of the layer. The base zoom is
`[sources.tippecanoe] base_zoom` if set, else the layer's own `max_zoom`; at and
above it every feature is kept, unchanged.

- **Points** (and label points) are kept with probability `drop_rate^-(base - z)`:
  with the default 2.5, 40% one zoom below the base, 16% two below, and so on. The
  choice is a hash of the feature id (any type: integer, uuid or text; the
  one non-integer ids take as their [MVT id](#feature-ids)), made in
  PostgreSQL, so the dropped rows are never transferred. It assumes ids are
  unique: rows sharing an id are kept or dropped together. Points without an id
  are always kept.
- **Every tile keeps its first point**, as Tippecanoe keeps the first feature of
  each tile: the first in Tippecanoe's order, the quadkey of its position (west
  before east, then north before south, at every level), and of the label points,
  the first lying in the tile. So a tile with points always draws one, and a source
  of a handful of points shows them at every zoom much as Tippecanoe draws them:
  each alone in its tile from the zoom where they part.

  Finding it costs a pass over the tile's points, about 1.7 µs a point, which at
  zoom 0 of a large layer is seconds. So a tile of 2,048 rows or more (counted
  by the geometry column's spatial index, before the layer's `filter`) walks the
  quadtree instead: from the whole map down into the first quarter holding a
  point, 31 times, each step a few index lookups, the same point in a few
  milliseconds whatever the tile. The walk needs a table (not a view) whose
  geometry column is in EPSG:4326 or 3857 and has a GiST or SP-GiST index of its
  own; other layers, and label points, always take the pass. Its worst case is a
  `filter` that rejects the points early in the quadkey order (west and north
  first), where each step reads the rejected rows before it finds one: on a
  million points with a filter keeping only those east of 170°, zoom 0 took 1.3
  times as long as the pass.
- Full generation, on-demand renders and incremental updates keep the same points,
  and a point kept at one zoom is kept at every deeper one. An edit changes which
  other points are kept only where it changes a tile's first point, in tiles that
  hold the edited point, which the update redraws.
- **Lines and polygons**, part by part for multi-geometries: a part whose bounding
  box is under one tile unit (1/4096 of the tile) both wide and tall is dropped,
  and the rest are simplified with Douglas-Peucker to one tile unit, unless the
  layer sets `simplify_tolerance`. Simplification runs in Web Mercator with a
  tolerance that depends only on the zoom, so a shape crossing tiles is simplified
  identically in each and their shared edges line up. Tippecanoe merges tiny
  polygons into representative squares instead, so its lowest zooms are somewhat
  smaller.
- A tile whose features were all reduced away isn't stored, but generation still
  descends into it, so the features appear again at the deeper zooms.

The base zoom never exceeds the layer's own `max_zoom`: a layer always draws every
feature at its deepest zoom.

`drop_rate = 1` keeps every point; `reduce_low_zooms = false` keeps every line and
polygon unsimplified.

**Updates of Tippecanoe and GDAL sources.** Their files are drawn by Tippecanoe or
GDAL, and an incremental update redraws the tiles it touches with the native
encoder. In a `tippecanoe` source it thins as above, with the source's
`drop_rate` and `base_zoom`: a redrawn tile keeps the first point Tippecanoe keeps,
but beyond it Tippecanoe picks every n-th point of the whole layer in its order
and tilefeed points by id, so the other points kept below the base zoom can differ
from those in the tiles around it. GDAL keeps every point at every zoom, so a
`gdal` source is never thinned. Both draw features near a tile's edge into the
neighbouring tiles' buffers too (`[sources.tippecanoe] buffer`, GDAL's 80 units of
4096; a `--buffer` or `-b` in `extra_args` wins over `buffer`, as it does in
Tippecanoe): an update redraws those tiles as well, so a moved or deleted feature
leaves no copy behind, and its `update_complete` event's areas grow by the buffer.
A redrawn tile draws the points and label points in its buffer as the generator
did (thinned as the tile's own), so icons and labels beside its edges stay whole;
lines and polygons are drawn without one. Tippecanoe's buffer goes on across the
antimeridian (a point at 179.999° is drawn in the westernmost tiles too), and so
do the tiles redrawn; GDAL's ends at the edge.

### Memory

No external dependencies. Reads each layer once (one query per layer), holds
the rows in memory, and cuts every tile from them with the native encoder's
selection, properties and thinning, clipping geometry to the tile. Much
faster than the native backend when there are many tiles, within a memory
budget (`[sources.memory] memory_limit_mb`, default 1024 MB) and with a
`fallback` for data that doesn't fit. Low-zoom tiles are held to a size
(`max_tile_bytes`, `max_tile_features`). See [Memory backend](memory-backend.md).

```toml
[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "memory"
```

### Auto

The recommended setting for a source built with the memory encoder.
`generation_backend = "auto"` estimates the data's size from the database
before loading (rows counted or estimated by the planner, bytes per row
measured on a sample) and:

- builds everything in memory when the estimate fits three quarters of the
  budget (`[sources.memory] memory_limit_mb`, or `[memory] memory_limit_mb` if
  lower);
- otherwise builds by chunks: quadtree tiles small enough to fit (down to
  `max_zoom - 2`), loaded one at a time, every tile below each cut from it,
  each freed before the next; zooms above the chunks are rendered tile by
  tile from PostGIS;
- renders the whole source tile by tile when not even one chunk fits, or
  without an estimate.

A load that outgrows the budget anyway is freed and the build re-plans with
smaller chunks or tile by tile, keeping the tiles it wrote. The tiles are the
same whichever way it builds. Each build cuts as many tiles at once as the
memory left allows (the budget, the process's limit and, on Linux, the
cgroup's limit and `MemAvailable`). See
[`auto`](memory-backend.md#auto-in-memory-by-chunks-or-tile-by-tile),
[Jobs and memory](memory-backend.md#jobs-and-memory) and a
[sizing example](memory-backend.md#sizing-example).

```toml
[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "auto"

[sources.memory]
memory_limit_mb = 768
```

### On demand

Nothing is generated up front. `generate` (and the generation `serve` runs at
startup) only writes an empty MBTiles with its metadata, including `bounds` (the
data extent), so it takes as long as one `ST_Extent` per layer however large the
data is. `serve` then renders each tile from PostGIS the first time it is
requested, with the native encoder, and stores it in the MBTiles, so every tile is
rendered once. It suits large datasets and deep zooms, where most tiles are never
looked at.

```toml
[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 10
max_zoom = 18
generation_backend = "on_demand"
```

- **Updates drop tiles instead of re-encoding them.** A change removes the tiles it
  touches from the MBTiles (one ranged delete per zoom, so a large area at deep
  zooms costs no more than a small one) and sends the usual `update_complete` event; the next
  request renders them from the new rows. A render that overlaps an update is served
  but not stored, so a tile drawn from the old rows can't outlive the change.
- **Empty tiles are not stored.** Tiles outside `bounds` are answered `204` without a
  query, and with the [tile cache](serving.md#tile-cache) enabled repeated requests
  for empty tiles inside it are served from memory. Updates widen `bounds` as data
  arrives, including for a source that started out empty.
- **Concurrent requests for one tile render it once**, empty or not, and at most
  `pool_size` renders run at a time. Rendering has a connection pool of its own, so
  `serve` can hold up to twice `pool_size` connections (plus the LISTEN one): size
  `pool_size` with that in mind.
- **Rows written during startup can be missed.** As with every backend, a change
  made between the extent query and the listener starting sends a notification
  nobody hears. Here that matters more: if it lies outside the startup `bounds`, its
  tiles stay empty until the row changes again or the server restarts.
- **A restart starts over.** Startup generation replaces the file, because the data
  may have changed while nothing was listening. `serve --skip-generate` keeps the
  tiles already rendered (they may be stale if rows changed in the meantime) and
  pre-builds nothing; its first connection drops only the tiles it rendered
  before it ([After a lost connection](#after-a-lost-connection)). It
  still starts without the database, serves what is stored, and renders once
  PostgreSQL is reachable.
- **Only `serve` renders.** `watch` and `run` keep the MBTiles consistent by dropping
  tiles, and `export` or publishing copies only the tiles rendered so far.
- With `[updates] listen = false` nothing drops tiles, so a rendered tile stays as it
  was rendered until the next restart.
- **Low zooms can be pre-built.** `[sources.memory] prebuild_max_zoom` builds
  zooms `min_zoom` through it as `auto` does (in the background under `serve`,
  once the listener LISTENs on the source's channel) and leaves deeper ones on
  demand. See
  [Pre-building an on-demand source](memory-backend.md#pre-building-an-on-demand-source).

## Watching source files

Data read through [OGR_FDW](ogr-fdw.md) (a GeoPackage, a shapefile, a GeoJSON
file…) can change without PostgreSQL knowing, so no trigger fires. List those
files in the source's `watch_files`, and `watch`, `run` and `serve` regenerate the
source when one changes:

```toml
[updates]
file_poll_secs = 5   # default

[[sources]]
name = "parcels"
mbtiles_path = "./parcels.mbtiles"
min_zoom = 0
max_zoom = 14
watch_files = ["/data/parcels.gpkg", "/data/roads/"]   # a directory: every file directly in it
```

- **Polled, not event-driven:** each path's size and modification time are checked
  every `file_poll_secs`, which also works on network shares and Docker bind mounts
  where filesystem events don't arrive. A directory counts every file directly
  inside it, so the parts of a shapefile (`.shp`, `.dbf`, `.shx`…) all count. A file
  counts its SQLite `-wal` and `-journal` too: a GeoPackage edited in WAL mode (as
  QGIS does) only touches its `-wal` until a checkpoint.
- **Settled changes only:** after a change, the source is regenerated once the
  files have stayed the same for a whole poll, so a copy still being written isn't
  read half-way. Files that never stop changing are regenerated after 12 polls
  anyway.
- **The whole source is regenerated**, with its backend, into a scratch file next
  to the MBTiles (`<mbtiles_path>.regen`). The result is swapped into the open file
  in one transaction, so `serve` keeps serving the old tiles while the new ones
  generate (requests to that source pause while the finished tiles are copied in),
  then clears its tile cache and sends `generate_complete` to webhooks
  and SSE clients (the map preview reloads). With `publish_on_generate`, the new
  file is published too. If generation fails (say PostgreSQL is down) the old tiles
  stay, and it is retried after 30 s, doubling up to 15 minutes, until it succeeds
  or the files change again.
- **Changed while stopped or starting:** at startup, a watched file newer than the
  MBTiles triggers a regeneration, so `serve --skip-generate` doesn't keep serving
  tiles older than their data. The files are noted before the startup generation,
  so one changed while it runs is regenerated after it.
- **The path is the one tilefeed sees.** OGR_FDW reads the file on the PostgreSQL
  server; tilefeed needs the same file under its own path (the same machine, or a
  shared volume). The two paths may differ.
- Regenerations count in `tilefeed_generate_total` and
  `tilefeed_generate_duration_seconds`, like the startup generation. They need the
  backend's tool (Tippecanoe or `ogr2ogr`), which `watch`, `run` and `serve` check
  for at startup when a source has `watch_files`.
- An incremental update that lands while a source regenerates would be lost by the
  swap, so the regeneration is redone (up to three times) when one does; an update
  encoded before a swap and written after it is encoded again. The third is
  swapped in anyway, except over a [catch-up](#after-a-lost-connection) that
  wrote meanwhile (newer than what it read): then it is retried like a failed
  one.
