#!/usr/bin/env bash
# Compare a full `generate` with the memory backend against the native one:
# wall time, queries sent to PostgreSQL, and the process's peak memory.
#
#   bench/memory.sh <tilefeed-binary> [backend[:limit_mb]...]
#
# Backends default to "native memory". A backend with ":<n>" builds with
# [sources.memory] memory_limit_mb = n (e.g. "auto:24" for a budget too small
# for the data, which `auto` builds by chunks). Load bench/data.sql with scale=0.5
# first (100,000 points; the source reads the first 20,000 parcels) into a
# PostgreSQL started with pg_stat_statements (see bench/README.md). Prints one
# TSV row per backend:
#   backend seconds tiles total_bytes queries peak_rss_mb
# Env: BENCH_PG_HOST (127.0.0.1), BENCH_PG_PORT (55432), BENCH_PG_USER
# (postgres), BENCH_PG_DB (postgres), BENCH_MAX_ZOOM (12), BENCH_POOL (4),
# BENCH_OUT (a temp dir; MBTiles and logs are kept there).
set -euo pipefail

bin=$1
shift
backends=${*:-native memory}
out=${BENCH_OUT:-$(mktemp -d)}
max_zoom=${BENCH_MAX_ZOOM:-12}
host=${BENCH_PG_HOST:-127.0.0.1}
port=${BENCH_PG_PORT:-55432}
user=${BENCH_PG_USER:-postgres}
db=${BENCH_PG_DB:-postgres}
mkdir -p "$out"

psql_() { PGOPTIONS=--client-min-messages=warning psql -X -q -t -A -h "$host" -p "$port" -U "$user" -d "$db" -c "$1"; }
psql_ "CREATE EXTENSION IF NOT EXISTS pg_stat_statements" >/dev/null

now() { perl -MTime::HiRes=time -e 'printf "%.2f", time'; }

# Peak resident memory of a command, in MB, from the platform's time(1).
peak_rss() {
  if /usr/bin/time -l true >/dev/null 2>&1; then
    # BSD/macOS: "maximum resident set size" in bytes
    awk '/maximum resident set size/ { printf "%.0f", $1 / 1048576 }' "$1"
  else
    # GNU: "Maximum resident set size (kbytes)"
    awk -F: '/Maximum resident set size/ { printf "%.0f", $2 / 1024 }' "$1"
  fi
}
time_flag=-v
/usr/bin/time -l true >/dev/null 2>&1 && time_flag=-l

for spec in $backends; do
  backend=${spec%%:*}
  limit=
  run=$backend
  if [[ $spec == *:* ]]; then
    limit=${spec#*:}
    run="$backend-${limit}mb"
  fi
  mbtiles="$out/$run.mbtiles"
  cfg="$out/$run.toml"
  rm -f "$mbtiles" "$mbtiles"-*
  cat >"$cfg" <<TOML
[database]
host = "$host"
port = $port
user = "$user"
password = ""
dbname = "$db"
pool_size = ${BENCH_POOL:-4}

[[sources]]
name = "bench"
mbtiles_path = "$mbtiles"
min_zoom = 0
max_zoom = $max_zoom
generation_backend = "$backend"
${limit:+
[sources.memory]
memory_limit_mb = $limit
}
[[sources.layers]]
name = "points"
schema = "bench"
table = "points_4326"
id_column = "id"
properties = ["name", "kind"]

[[sources.layers]]
name = "parcels"
schema = "bench"
table = "parcels_4326"
id_column = "id"
properties = ["owner", "area_class"]
filter = "id <= 20000"
min_zoom = 6
TOML
  psql_ "SELECT pg_stat_statements_reset()" >/dev/null
  start=$(now)
  RUST_LOG=info /usr/bin/time $time_flag "$bin" -c "$cfg" generate \
    >"$out/$run.log" 2>"$out/$run.time" \
    || { echo "generation failed, see $out/$run.log and $out/$run.time" >&2; exit 1; }
  end=$(now)
  # Every statement but the reset and this count.
  queries=$(psql_ "SELECT coalesce(sum(calls), 0) FROM pg_stat_statements
                   WHERE query NOT ILIKE '%pg_stat_statements%'")
  stats=$(sqlite3 -separator $'\t' "$mbtiles" \
    "SELECT count(*), coalesce(sum(length(tile_data)), 0) FROM tiles")
  printf '%s\t%.2f\t%s\t%s\t%s\n' "$run" "$(echo "$end - $start" | bc)" "$stats" \
    "$queries" "$(peak_rss "$out/$run.time")"
done
