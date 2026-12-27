# Admin API

The admin API adds, replaces and removes sources while `tilefeed serve` runs,
so one process can serve many tenants' sources and pick up new ones as they
are created, without a restart or a config change. It is off unless the config
has an `[admin]` section.

- [Setup](#setup)
- [Nothing is persisted](#nothing-is-persisted)
- [Authentication](#authentication)
- [Endpoints](#endpoints): [`PUT /admin/sources/{id}`](#put-adminsourcesid),
  [`DELETE /admin/sources/{id}`](#delete-adminsourcesid),
  [`GET /admin/sources`](#get-adminsources),
  [`GET /admin/sources/{id}`](#get-adminsourcesid),
  [`GET /admin/health`](#get-adminhealth)
- [Errors](#errors)
- [Source definitions](#source-definitions)
- [Databases and pools](#databases-and-pools)
- [Updates (LISTEN/NOTIFY)](#updates-listennotify)
- [Fairness and limits](#fairness-and-limits)
- [Serving](#serving)
- [Security notes](#security-notes)

## Setup

```toml
[database]                 # the default database: sources without their own use it
host = "localhost"
port = 5432
user = "tilefeed"
password = "secret"
dbname = "tenants"

[admin]
bind = "127.0.0.1:3001"    # or a Unix socket: "/run/tilefeed/admin.sock" (or "unix:/run/…")
token_env = "TILEFEED_ADMIN_TOKEN"   # default
cache_dir = "/var/lib/tilefeed/sources"
# files_dir = "/var/lib/tilefeed/tiles"  # files sources serve (default: cache_dir)
# password_env_prefix = "TILEFEED_PG_"   # default

[source_pools]             # pools of admin sources (all defaults shown)
# max_size = 2
# idle_timeout_secs = 300
# connect_timeout_secs = 5
# query_timeout_secs = 30

[updates]
# listen_database = { dbname = "tenants" }   # default: [database]

[serve]
# max_concurrent_renders = 64                # over every source
```

`[[sources]]` may be left out entirely: every source can come from the admin
API. Sources from the config file and from the API are served side by side;
the API can't change or remove the config file's.

| `[admin]` key | Default | |
|---|---|---|
| `bind` | required | `host:port`, or a Unix socket path (`/…` or `unix:/…`, created with mode `0600`; a stale socket file is replaced). Keep a TCP address private: a non-loopback address is logged as a warning. The admin API never shares the tile port. |
| `token_env` | `TILEFEED_ADMIN_TOKEN` | Environment variable holding the bearer token. **`serve` refuses to start** when it is unset or shorter than 16 characters. |
| `cache_dir` | required | Directory for admin sources' MBTiles. Created if missing. tilefeed owns its `on_demand/` subdirectory (render caches) and empties it at startup, and its `builds/` subdirectory (pre-build work files, removed at startup unless another process is building into one, and crash journals, kept across restarts), so **two running processes must not share a `cache_dir`** (in a rolling restart, give each its own). Without `files_dir`, the files sources serve are here too. |
| `files_dir` | none | Directory of the files that sources serving a file name in `mbtiles_path` (see [Backends and `mbtiles_path`](#backends-and-mbtiles_path)), instead of `cache_dir`. It must exist when `serve` starts (it isn't created: a typo would otherwise serve from an empty directory), and can't be inside `cache_dir/on_demand/` or `cache_dir/builds/`. tilefeed never creates, deletes or empties anything in it, so it can outlive a process whose `cache_dir` is thrown away, and two processes (a rolling restart) may serve the same files from it. |
| `password_env_prefix` | `TILEFEED_PG_` | A definition's `database.password_env` must start with this, so a definition can't read any other environment variable. |

The admin API only runs under `serve`; `watch` and `run` ignore `[admin]`
with a warning.

## Nothing is persisted

Sources added through the API live in the process's memory only. After a
restart only the config file's sources exist: **whatever manages the sources
must PUT every one of them again** (a PUT of an existing id replaces it, so
re-sending the full set is always safe). Poll `GET /admin/health` or
`GET /admin/sources` to notice a restart: an empty list, or `version`s lower
than before.

On-demand render caches start empty after a restart (the data may have
changed while nothing listened), as config file on-demand sources do.

Pre-builds start afresh too (their work files are removed at startup: the
data may have changed meanwhile), but their crash journals stay under
`cache_dir/builds/`, by source id and definition fingerprint: a PUT of a
definition whose pre-build crashed the process steps down (see
[Crashes and recovery](memory-backend.md#crashes-and-recovery)). A journal
whose source isn't PUT again with the same definition is removed once it has
been left alone for an hour (checked hourly).

## Authentication

Every request, to every path, needs

```
Authorization: Bearer <token>
```

with the token from `token_env`. The scheme is case-insensitive. The token is
compared in constant time (both sides are hashed with SHA-256 first). Without
it, or with a wrong one, every path answers `401`, whether it exists or not:

```http
HTTP/1.1 401 Unauthorized
WWW-Authenticate: Bearer
Content-Type: application/json

{"error":{"code":"unauthorized","message":"missing or wrong bearer token"}}
```

## Endpoints

All bodies are JSON (`Content-Type: application/json`), except `204` responses,
which have none.

| Method and path | Success | Errors |
|---|---|---|
| `PUT /admin/sources/{id}` | `201` created, `200` replaced | `400`, `401`, `409`, `413`, `422`, `503`, `500` |
| `DELETE /admin/sources/{id}` | `204` | `401`, `404`, `409` |
| `GET /admin/sources` | `200` | `401` |
| `GET /admin/sources/{id}` | `200` | `401`, `404` |
| `POST /admin/sources/{id}/build/reset` | `200` | `401`, `404`, `409` |
| `GET /admin/health` | `200` | `401` |

Any other path is a `404` (`not_found`); another method on a known path is a
`405` with an empty body.

### `PUT /admin/sources/{id}`

Create the source `id`, or replace it. The body is a full
[source definition](#source-definitions): the same keys as a `[[sources]]`
entry of the config file, as JSON. A replace is not a patch: keys left out
take their defaults.

```http
PUT /admin/sources/tenant-42-parks HTTP/1.1
Authorization: Bearer …
Content-Type: application/json

{
  "generation_backend": "on_demand",
  "min_zoom": 0,
  "max_zoom": 14,
  "channel": "tenant_42",
  "database": { "user": "tenant_42", "password": "…" },
  "layers": [
    {
      "name": "parks",
      "schema": "tenant_42",
      "table": "parks",
      "properties": ["name", "kind"],
      "label_points": [{ "method": "point_on_surface", "suffix": "_labels" }]
    }
  ]
}
```

What happens, in order:

1. **Validation**, with the same checks and messages as loading a config file
   (zoom ranges, layer name clashes, `label_points`, channel and identifier
   rules, `database` keys), plus the [admin rules](#admin-rules). Failure: `400`.
2. **Preparation**: the database settings are resolved (`password_env` read)
   and the source's pool found or built (no connection yet). An on-demand
   source that draws differently from the one it replaces (or is new) gets a
   fresh render cache, and its data's extent is read from its database (renders
   keep to it): this is the only point where a PUT touches the database, and
   it is bounded by `connect_timeout_secs + query_timeout_secs`. A source
   serving a file opens it. Failure: `422` or `503`.
3. **Swap**. Nothing changed before this point, so a failed PUT leaves the
   running source exactly as it was. The new definition replaces the old one
   whole: requests already resolved to the old one finish on it (whatever they
   render or read then is served to them but neither stored nor cached), and
   every later request gets the new one. No other source is touched.

The cached tiles of a replaced source (the in-memory tile cache and an
on-demand source's render cache) are dropped when the new definition **draws
differently**: other layers or layer settings, zooms, backend, Tippecanoe
settings, the `memory` settings that shape tiles (`bounds`, `buffer`,
`max_tile_bytes`, `max_tile_features`, `tiny_polygons`) of a source drawn by
the memory encoder, or another database host, port, `dbname` or `user`
(another role may see other rows). A change of `password`, TLS settings, `channel` or
`max_concurrent_renders` keeps them (the tiles are still right), and reads
nothing from the database. So does a change of `database.statement_timeout_ms`,
`database.application_name` or `database.jit`. One exception: an on-demand
source moved to another `channel` gets a fresh render cache (and its extent is
read again). Writes announced on that channel before the listener LISTENs
there reach nobody, so what it rendered until then is dropped at that point,
as at a first connection (see
[After a lost connection](configuration.md#after-a-lost-connection)).

The listener starts LISTENing on a channel no other source used moments after
the response; `GET /admin/health` lists the channels it LISTENs on.

An on-demand source with `"memory": {"prebuild_max_zoom": …}` starts
[pre-building](memory-backend.md#pre-building-an-on-demand-source) its low
zooms in memory in the background once the PUT has swapped it in; the
response doesn't wait for it, and tiles render on demand meanwhile. Follow it
in `state.build`. A replace that keeps the render cache and the same `memory`
settings lets a running pre-build carry on; any other replace (and a DELETE)
cancels it, and the new definition starts its own.

Response (`201 Created` for a new source, `200 OK` for a replaced one):

```json
{
  "result": "created",
  "cache_cleared": false,
  "source": { … the source view, as GET /admin/sources/{id} … }
}
```

| Field | |
|---|---|
| `result` | `"created"` or `"replaced"` |
| `cache_cleared` | Whether the replaced source's cached tiles were dropped. Always `false` for `created`. |
| `source` | The [source view](#source-view). |

### `DELETE /admin/sources/{id}`

Remove the source. `204 No Content` with no body. Its tiles and TileJSON are
`404` from the next request on, its channel is UNLISTENed when no other source
uses it, its connections close when no other source shares its pool, its
metrics series are dropped, and an on-demand source's render cache file is
deleted (once the last request using it finishes). An MBTiles file a source
served (a non-on-demand source) is left where it is.

`404` (`not_found`) when there is no such source; `409` (`config_source`) for
a source of the config file.

Its pre-build, if any, is cancelled, and its work file and crash journal are
deleted.

### `POST /admin/sources/{id}/build/reset`

Start the source's pre-build over after crashes stepped it down or disabled
it (see [Crashes and recovery](memory-backend.md#crashes-and-recovery)): its
crash count goes back to zero and a new pre-build starts in the background,
the usual way, cancelling one that runs. Config file sources too. No body.

```json
{ "result": "reset", "source": { … source view … } }
```

`404` (`not_found`) when there is no such source; `409` (`no_prebuild`) for a
source without `[sources.memory] prebuild_max_zoom`.

### `GET /admin/sources`

Every source, config file and API, sorted by id:

```json
{ "sources": [ { … source view … }, … ] }
```

### `GET /admin/sources/{id}`

One [source view](#source-view), or `404` (`not_found`).

### Source view

```json
{
  "id": "tenant-42-parks",
  "origin": "admin",
  "version": 7,
  "updated_at": 1798206284,
  "definition": {
    "name": "tenant-42-parks",
    "generation_backend": "on_demand",
    "min_zoom": 0,
    "max_zoom": 14,
    "mbtiles_path": "on_demand/tenant-42-parks-3.mbtiles",
    "channel": "tenant_42",
    "database": { "user": "tenant_42", "password": "[redacted]" },
    "layers": [
      {
        "name": "parks",
        "schema": "tenant_42",
        "table": "parks",
        "properties": ["name", "kind"],
        "label_points": [{ "method": "point_on_surface", "suffix": "_labels" }],
        "label_point_method": "point_on_surface",
        "generate_label_points": false,
        "generate_boundary_lines": false
      }
    ],
    "tippecanoe": {},
    "watch_files": []
  },
  "state": {
    "channel": "tenant_42",
    "max_concurrent_renders": 2,
    "renders_in_flight": 0,
    "render_failures": 0,
    "update_failures": 0,
    "last_error": null,
    "pool": { "database": "tenant_42@db.internal:5432/tenants", "connections": 1, "idle": 1, "max": 2 },
    "build": null
  },
  "status": {
    "state": "updating",
    "pending_updates": 2,
    "last_change_at": "2026-12-26T09:30:00.250Z",
    "last_update_at": "2026-12-26T09:29:41.912Z",
    "last_update_tiles": 6,
    "last_generate_at": null,
    "last_generate_ms": null
  }
}
```

| Field | |
|---|---|
| `id` | The source id: tiles are at `/{id}/{z}/{x}/{y}.pbf`, TileJSON at `/{id}.json`. |
| `origin` | `"admin"` or `"config"` (a config file source: read-only here). |
| `version` | Increases with every definition (PUT) within one process run (config sources take the first numbers) and starts again after a restart. Opaque otherwise. |
| `updated_at` | Unix time (seconds) of the PUT that made this definition. |
| `definition` | The definition as stored, with unset keys left out and defaults filled in. It is not meant to be sent back as a PUT: keep your own copy of what you PUT. **Passwords are always `"[redacted]"`**; `password_env` shows the variable's name. An admin source's `mbtiles_path` is relative to `files_dir` (else `cache_dir`), as it was PUT; an on-demand source's is the render cache tilefeed chose, relative to `cache_dir` (informational). A config source's is as in the config file. |
| `state.channel` | The NOTIFY channel the source's updates are heard on (its `channel`, else `[updates] channel`). |
| `state.max_concurrent_renders` | The source's cap on concurrent on-demand renders. |
| `state.renders_in_flight` | On-demand renders running now. |
| `state.render_failures`, `state.update_failures` | Failed renders and update batches since this definition was PUT. |
| `state.last_error` | `{"message": "…", "at": <unix seconds>}` of the latest failed render or update, or `null`. Messages name tables and servers, never passwords. |
| `state.pool` | The source's connection pool: `database` is `user@host:port/dbname` (no password); `connections` open, `idle` of them, `max`. `null` for a config source on `[database]`. |
| `state.build` | The source's [pre-build](memory-backend.md#pre-building-an-on-demand-source), `null` when it has none (see below). |
| `status` | What its updates are doing: updates waiting, the last change, update and generation (see [Update status](#update-status)). |

`state.build`, while a pre-build runs and after it ends:

```json
{
  "state": "cutting",
  "mode": "memory",
  "min_zoom": 0,
  "max_zoom": 10,
  "zoom": 7,
  "progress": 0.64,
  "rows": 1250000,
  "tiles": 18342,
  "features_dropped": 0,
  "peak_memory_mb": 412.5,
  "plan": {
    "reason": "estimated 1840 MB, over the 576 MB data may take of its 768 MB budget",
    "estimate_mb": 1840.2,
    "budget_mb": 768.0,
    "chunks_done": 9,
    "chunks_planned": 14,
    "split_zooms": [5, 6],
    "per_tile_tiles": 21,
    "switches": 0
  },
  "jobs": {
    "jobs": 3,
    "configured": 8,
    "reason": "8 → 3 jobs: 410 MB available (cgroup), 120.0 MB per job"
  },
  "recovery": {
    "attempt": 2,
    "crashes": 1,
    "step": "fewer_jobs",
    "resumed_units": 1204,
    "panics": 0
  },
  "error": null,
  "started_at": 1798206284,
  "finished_at": null
}
```

| Field | |
|---|---|
| `state` | `queued` (waiting for a build slot, `[memory] max_concurrent_builds`, or for the backoff after a crash), `loading` (reading the rows), `cutting`, `done`, `failed`, `cancelled`, or `disabled` (not run after five crashes in a row: its tiles render on demand; see `recovery` and `error`) |
| `mode` | How it builds (see [`auto`](memory-backend.md#auto-in-memory-by-chunks-or-tile-by-tile)): `memory` (everything loaded at once), `chunked` (one quadtree tile's rows at a time) or `per_tile` (tile by tile from PostGIS) |
| `min_zoom`, `max_zoom` | The zooms being pre-built |
| `zoom` | The zoom being cut now; `null` when not cutting |
| `progress` | 0 to 1: chunks cut out of those planned so far (`chunked`), else zooms done |
| `rows` | Rows loaded so far (every chunk's) |
| `tiles` | Tiles written |
| `features_dropped` | Features left out to keep low-zoom tiles within `max_tile_bytes` and `max_tile_features` |
| `peak_memory_mb` | The most memory the build held: loaded data and tiles being cut |
| `plan` | Why it took its path: `reason`; `estimate_mb`, the data's estimated size before loading (absent without an estimate); `budget_mb`; `chunks_done` of `chunks_planned`; `split_zooms`, the shallowest and deepest zoom of the chunks cut (absent with none); `per_tile_tiles`, tiles rendered from PostGIS one by one; `switches`, loads that outgrew their estimate, after which the build re-planned |
| `jobs` | Tiles cut (or rendered) at once now: `jobs` of the `configured` `[memory] threads` (half of them after a crash), and `reason`, the memory that decided it (see [Jobs and memory](memory-backend.md#jobs-and-memory)) |
| `recovery` | How the build follows earlier attempts that didn't finish (see [Crashes and recovery](memory-backend.md#crashes-and-recovery)): `attempt`, the attempts at this definition, this one included; `crashes`, the attempts before it that crashed (or stopped short of memory) in a row; `step`, how far it stepped down because of them: `full`, `fewer_jobs`, `chunked`, `deeper_chunks`, `per_tile` or `disabled`; `resumed_units`, zooms, chunks and tiles the work file an earlier attempt left already had, not built again; `panics`, tile jobs that panicked (each tried again, then rendered on its own) |
| `error` | Why it failed (for example, the memory limit it would have gone over), or why it is disabled, else `null` |
| `started_at`, `finished_at` | Unix seconds; `finished_at` is `null` until it ends |

### Update status

`status` in a source view is the object `GET /status` on the tile port shows
for config file sources; its fields, its states and what `pending_updates`
counts are described in [Update status](serving.md#update-status). For an
on-demand source, `pending_updates` counts the changes whose rendered tiles
aren't dropped yet, and `last_update_at` is when rendered tiles were last
dropped (for an update, or all of them after a lost connection). It is read
from memory, so polling `GET /admin/sources` for every source's status is
cheap.

A PUT that replaces a source keeps its whole `status` when the new definition
keeps its tiles (the same file, or an on-demand source that draws the same).
Otherwise the new definition keeps `pending_updates` (the updates waiting for
the old definition are applied to the new one) and `last_change_at`, and its
`last_update_*` and `last_generate_*` start at `null`. A source removed and
PUT again starts afresh.

### `GET /admin/health`

```json
{
  "status": "ok",
  "sources": { "total": 3, "config": 1, "admin": 2 },
  "listener": { "enabled": true, "connected": true, "channels": ["tenant_42", "tile_update"] },
  "pools": [
    { "database": "tenant_42@db.internal:5432/tenants", "connections": 1, "idle": 1, "max": 2 }
  ],
  "per_source": [
    {
      "id": "tenant-42-parks",
      "origin": "admin",
      "version": 7,
      "renders_in_flight": 0,
      "render_failures": 0,
      "update_failures": 0,
      "last_error": null
    }
  ]
}
```

`status` is `"degraded"` when LISTEN is enabled (`[updates] listen`, default
true) but the listener is not connected (it reconnects with backoff), else
`"ok"`. The response is `200` either way. `GET /health` on the tile port is
unchanged (`ok`) and shows no sources.

## Errors

Every error has the same body:

```json
{ "error": { "code": "invalid_definition", "message": "layer 'parks' in source 'tenant-42-parks': min_zoom 16 is outside the source's zoom range 0..=14" } }
```

`code` is stable and meant for programs; `message` is for people and may change.

| Status | `code` | When |
|---|---|---|
| `400` | `invalid_id` | The id in the URL breaks the [id rules](#admin-rules). |
| `400` | `invalid_json` | The body is not JSON. |
| `400` | `invalid_definition` | The definition fails validation: a config file check, an unknown key, a wrong type, an [admin rule](#admin-rules), `database` settings that can't be used (`password_env` unset, `verify-ca` without `sslrootcert`). |
| `401` | `unauthorized` | Missing or wrong token. |
| `404` | `not_found` | No such source, or no such endpoint. |
| `409` | `config_source` | The id belongs to a config file source. |
| `409` | `path_in_use` | Another source (or a PUT in progress) serves that `mbtiles_path`. |
| `413` | — | Body over 2 MB (plain-text body). |
| `422` | `database_error` | The database rejected the source: a missing table, a permission the role lacks, a failed login. |
| `422` | `mbtiles_error` | A non-on-demand source's `mbtiles_path` doesn't exist or isn't an MBTiles file. |
| `503` | `database_unavailable` | The database couldn't be reached, or reading the extent timed out. Safe to retry. |
| `500` | `mbtiles_error` | The render cache couldn't be created (disk full, permissions). |

## Source definitions

A definition is a `[[sources]]` entry as JSON: every key of the
[configuration reference](configuration.md#sources) (`generation_backend`,
`min_zoom`, `max_zoom`, `layers` with all their keys, `tippecanoe`, plus
`database`, `channel` and `max_concurrent_renders` below), with the same
defaults. Numbers must be JSON numbers and booleans JSON booleans.

### Admin rules

On top of the config file's checks:

- **Ids** are 1–64 characters of `a-z`, `0-9`, `_` and `-`, starting with a
  letter or digit. They appear in tile URLs and file names, so nothing that
  could be a path (`/`, `.`, `..`), differ only by case, or need escaping.
- **`name`** may be left out (it is the id); when given it must equal the id.
- **Unknown keys are an error** (`unknown key layers[0].colour`), so a typo
  can't silently fall back to a default.
- **`watch_files`** isn't supported.
- **`database.password_env`** must start with `[admin] password_env_prefix`.
- **Table, schema and column names** can't contain a double quote (this holds
  for config files too). `filter` is a raw SQL expression, as in a config file:
  it runs with the source's role, so never build it from end-user input.

### Backends and `mbtiles_path`

tilefeed never *generates* an admin source:

- **`"on_demand"`** (what you'll usually want): tiles are rendered from
  PostGIS when first requested and kept in a render cache tilefeed creates
  under `cache_dir/on_demand/`. Don't send `mbtiles_path` (`400`).
- **Any other backend** serves an MBTiles file you built (for example with
  `tilefeed generate`) and applies incremental updates to it. `mbtiles_path` is
  relative to `files_dir` when it is set, else to `cache_dir` (default
  `{id}.mbtiles`): segments of `a-z`, `0-9`, `_`, `-` and `.`, none starting
  with `.` (so no `..`, and no absolute path), ending in `.mbtiles`, in a
  directory that exists (without `files_dir`, not under `on_demand/`).
  Neither the file nor a directory may lead out of that directory, or into
  `cache_dir/on_demand/`, through a symlink. The file must exist
  (`422 mbtiles_error`), and only one source may serve it (`409 path_in_use`,
  whatever name it goes by). tilefeed never deletes it.

  The PUT opens the file as it is: nothing is generated or rewritten (whatever
  the backend says), and updates heard from then on are applied to it. The
  backend only says how those updates draw tiles, so give the one the file was
  built with, with the same layers, zooms and settings. Replacing an on-demand
  source with its built file this way is safe at any moment: a NOTIFY sent once
  the PUT has returned reaches the file, and an update that was being applied
  to the on-demand definition during the PUT is applied to the file too.

  ```sh
  # A builder, separately: generate into a work location, then move the
  # finished file into files_dir.
  tilefeed generate -c job.toml        # [[sources]] mbtiles_path = "/builds/42/out.mbtiles"
  mv /builds/42/out.mbtiles /var/lib/tilefeed/tiles/parks-42.mbtiles
  curl -X PUT …/admin/sources/parks -d '{"generation_backend": "auto",
    "mbtiles_path": "parks-42.mbtiles", "channel": "tenant_42", "layers": […]}'
  ```

## Databases and pools

A source's `database` holds its own connection settings; every key it leaves
out comes from `[database]`:

```json
"database": {
  "host": "db.internal", "port": 5432, "dbname": "tenants",
  "user": "tenant_42", "password": "…",
  "sslmode": "verify-full", "sslrootcert": "/etc/ssl/db-ca.pem"
}
```

- `password` or `password_env` (an environment variable's name, read at PUT
  time); not both. Without either, `[database]`'s password is used only when
  host, port, user, `sslmode` and `sslrootcert` are all `[database]`'s, so it
  is never sent to another server, for another role or over weaker TLS;
  otherwise no password (trust, peer or certificate authentication).
- A source without `database` uses `[database]`'s settings.
- Sources with identical settings (all of them, password included) share one
  pool. A pool holds at most `[source_pools] max_size` connections (default 2),
  opens none until the first query, closes connections idle for
  `idle_timeout_secs`, and goes away with the last source using it.
- Connecting gives up after `connect_timeout_secs`; waiting for a free
  connection after `query_timeout_secs`; and every statement runs with
  `statement_timeout = query_timeout_secs` (sent as a startup option, which
  some poolers such as PgBouncer reject unless configured to ignore it), or
  the definition's own `database.statement_timeout_ms` when it sets one.
  `[database] statement_timeout_ms` never reaches these pools, so a render
  abandoned after `query_timeout_secs` doesn't leave its statement holding one
  of the pool's connections.
- `database.application_name` names the pool's connections in
  `pg_stat_activity`; it defaults to `[database]`'s (see the
  [configuration reference](configuration.md#database)). `database.jit`
  (`true` keeps the server's JIT; by default the pool's connections run with
  `jit = off`, see [JIT](configuration.md#jit)) defaults to `[database]`'s too.
  Sources that differ in any of these keys don't share a pool. Neither changes a source's pre-build
  fingerprint (nor do `password`, `password_env`, `sslmode` and
  `sslrootcert`), so changing them keeps its crash journal and work file.
- Passwords never appear in logs, errors, the admin API, metrics or TileJSON.

Config file sources may have a `database` too; they then use a pool from
`[source_pools]` as well for renders and updates. Their full generation (at
startup, or for `watch_files`) runs through a pool of its own, sized like
`[database]`'s and without the `query_timeout_secs` statement timeout, since an
export is one long query (a `statement_timeout_ms` of theirs still applies). Config sources without a `database` keep using `[database]` exactly as
before.

## Updates (LISTEN/NOTIFY)

One connection, to `[updates] listen_database` (keys default to
`[database]`'s, like a source's `database`), LISTENs on the union of every
source's `channel` (default `[updates] channel`, itself `tile_update` by
default). It LISTENs on a channel when the first source using it appears and
UNLISTENs when the last one goes; after a lost connection it reconnects with
backoff, LISTENs on all of them again, and then brings every source up to
date, since what was written meanwhile was never announced: on-demand sources
drop their rendered tiles (and widen `bounds` to the data), sources serving a
file have their stored tiles redrawn. That includes sources PUT while it was
down. See [After a lost connection](configuration.md#after-a-lost-connection).

A notification goes to every source on its channel that has its layer name
(the trigger's first argument), so tenants can use the same layer names as
long as each has its own channel:

```sql
-- tenant 42's tables announce changes on its own channel
CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON tenant_42.parks
  FOR EACH ROW EXECUTE FUNCTION notify_tile_update('parks', '', 'tenant_42');
```

Each source applies its updates in a task of its own (debounced per source),
through its own pool, so a slow tenant database delays only that tenant's
updates. A batch that fails (the database unreachable, every connection busy
rendering) is tried again after 1, 2 and 4 seconds, together with the
notifications that arrived meanwhile, before it is given up on (logged, and
counted in `update_failures`). A batch running while its source is replaced is
applied again to the new definition.

NOTIFY doesn't cross databases: only sources whose tables live in the listen
database are updated by notifications. Sources in other databases are served,
but their render caches only change when the source is replaced with a
definition that draws differently.

## Fairness and limits

- **Per source**: at most `max_concurrent_renders` on-demand renders at once
  (definition key; default the size of the source's pool, 2). More requests
  for that source wait.
- **Globally**: at most `[serve] max_concurrent_renders` (default 64) over
  every source. A request takes its source's permit before a global one, so a
  source whose database hangs holds at most its own share of the global ones.
- A render of a pooled source is abandoned after `query_timeout_secs` (`500`
  for that tile, counted in `render_failures`, `last_error` set). Concurrent
  requests for one tile share one render.
- The in-memory tile cache (`[serve.cache] max_size_mb`) is one budget for
  every source.
- Errors are per source: a failing database fails its own tiles and updates
  and nothing else.

## Serving

Admin sources are served exactly like config file sources: tiles at
`/{id}/{z}/{x}/{y}.pbf`, TileJSON at `/{id}.json`, updates on `/events`
(`?source={id}` works), all resolved per request: a source added is served by
the next request, a removed one is `404`. The map preview at `/` lists only
the config file's sources (it's public, and admin source ids may identify
tenants).

Metrics (see [Metrics](metrics.md)) carry admin sources under their id like
any other, and drop a source's series when it is deleted. `tilefeed_sources`,
`tilefeed_source_pools`, `tilefeed_listen_channels`,
`tilefeed_renders_in_flight` and `tilefeed_admin_requests_total` describe the
dynamic state.

## Security notes

- The tile endpoints, TileJSON and `/events` are public as always: anyone who
  can reach the tile port can fetch any source's tiles by id, and an `/events`
  stream without `?source=` carries every source's update events. For
  tenant-separated access, put tilefeed behind a gateway that checks which ids
  a client may use.
- Keep the admin API on loopback, a private network or a Unix socket. The token
  holder can point sources at any database host tilefeed can reach, and run
  `filter` SQL with the roles it is given.
