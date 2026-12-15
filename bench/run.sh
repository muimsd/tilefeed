#!/usr/bin/env bash
# Time full generation of the bench sources with one tilefeed binary.
#
#   bench/run.sh <tilefeed-binary> <label> [backend...]
#
# Backends default to "native tippecanoe". Load bench/data.sql first (see
# bench/README.md). Prints one TSV row per source and backend:
#   label backend source seconds tiles total_bytes max_tile_bytes
# Env: BENCH_PG_HOST (127.0.0.1), BENCH_PG_PORT (55432), BENCH_PG_USER
# (postgres), BENCH_PG_DB (postgres), BENCH_MAX_ZOOM (12), BENCH_POOL (4),
# BENCH_OUT (a temp dir; MBTiles are kept there for `tilefeed diff`).
set -euo pipefail

bin=$1 label=$2
shift 2
backends=${*:-native tippecanoe}
out=${BENCH_OUT:-$(mktemp -d)}
max_zoom=${BENCH_MAX_ZOOM:-12}
mkdir -p "$out"

# name table properties min_zoom
sources=(
  "points points_4326 name,kind 0"
  "parcels_4326 parcels_4326 owner,area_class 6"
  "parcels_3857 parcels_3857 owner,area_class 6"
)

now() { perl -MTime::HiRes=time -e 'printf "%.2f", time'; }

for backend in $backends; do
  for spec in "${sources[@]}"; do
    read -r name table props min_zoom <<<"$spec"
    mbtiles="$out/$label-$backend-$name.mbtiles"
    cfg="$out/$label-$backend-$name.toml"
    rm -f "$mbtiles" "$mbtiles"-*
    props_toml=$(printf '"%s", ' ${props//,/ })
    cat >"$cfg" <<TOML
[database]
host = "${BENCH_PG_HOST:-127.0.0.1}"
port = ${BENCH_PG_PORT:-55432}
user = "${BENCH_PG_USER:-postgres}"
password = ""
dbname = "${BENCH_PG_DB:-postgres}"
pool_size = ${BENCH_POOL:-4}

[[sources]]
name = "$name"
mbtiles_path = "$mbtiles"
min_zoom = $min_zoom
max_zoom = $max_zoom
generation_backend = "$backend"

[[sources.layers]]
name = "$name"
schema = "bench"
table = "$table"
geometry_column = "geom"
id_column = "id"
properties = [${props_toml%, }]
TOML
    start=$(now)
    RUST_LOG=warn "$bin" -c "$cfg" generate >"$out/$label-$backend-$name.log" 2>&1 \
      || { echo "generation failed, see $out/$label-$backend-$name.log" >&2; exit 1; }
    end=$(now)
    stats=$(sqlite3 -separator $'\t' "$mbtiles" \
      "SELECT count(*), coalesce(sum(length(tile_data)), 0), coalesce(max(length(tile_data)), 0) FROM tiles")
    printf '%s\t%s\t%s\t%.2f\t%s\n' "$label" "$backend" "$name" "$(echo "$end - $start" | bc)" "$stats"
  done
done
