#!/usr/bin/env bash
#
# Smoke-test a Linux release file on another distribution.
#
#   scripts/release-smoke-test.sh db <dir>     # on the runner: TLS-only PostGIS
#   scripts/release-smoke-test.sh run <file>   # in a distribution's container
#
# release.yml's verify-linux job runs `db` once, then `run` in a container of
# each distribution (rockylinux:8, debian:10, ubuntu:20.04 ... ubuntu:24.04)
# for each file built for it: a tar.gz's binary, a .deb or an .rpm. A package
# is installed with dpkg or rpm, which refuse it when its Depends/Requires
# (libc6 >= ..., libc.so.6(GLIBC_...)) aren't met, so the dependencies are
# tested too, not just the binary.
#
# `run` needs only bash, coreutils and dpkg/rpm: it is the same script on every
# image, and none of them has to install anything (debian:10's repositories
# are archived). It connects to the database `db` started, through
# verify-full TLS (so rustls and ring do a real handshake and verify a chain),
# builds tiles with the memory backend (SQLite, the allocator, threads), and
# reads the MBTiles back with inspect, export and diff.
#
# `db` starts PostgreSQL with PostGIS in a container named `pg` on the Docker
# network `tilefeed-smoke`, accepting TCP connections over TLS only, with a
# certificate for the host name `pg` signed by a throwaway CA. It writes the
# CA certificate and a config.toml for `run` into <dir>, which `run`'s
# container mounts at /smoke.

set -euo pipefail

NETWORK=tilefeed-smoke
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PG_IMAGE=tilefeed-smoke-pg

die() {
    echo "error: $*" >&2
    exit 1
}

start_db() {
    local dir=$1
    mkdir -p "$dir"
    dir=$(cd "$dir" && pwd)
    cd "$dir"

    # A CA and a server certificate for `pg`: verify-full checks both the
    # chain and the host name.
    openssl req -x509 -new -nodes -days 2 \
        -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -keyout ca.key -out ca.crt -subj "/CN=tilefeed smoke test CA" \
        -addext "basicConstraints=critical,CA:TRUE" \
        -addext "keyUsage=critical,keyCertSign,cRLSign"
    openssl req -new -nodes \
        -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -keyout server.key -out server.csr -subj "/CN=pg"
    printf '%s\n' \
        "subjectAltName=DNS:pg" \
        "basicConstraints=critical,CA:FALSE" \
        "keyUsage=critical,digitalSignature" \
        "extendedKeyUsage=serverAuth" >server.ext
    openssl x509 -req -days 2 -in server.csr -CA ca.crt -CAkey ca.key \
        -CAcreateserial -extfile server.ext -out server.crt

    # Throwaway database: trust auth, but TCP only over TLS.
    printf '%s\n' \
        "local all all trust" \
        "hostssl all all all trust" \
        "hostnossl all all all reject" >pg_hba.conf

    # The official image is multi-arch (postgis/postgis is amd64 only), and
    # apt.postgresql.org, already configured in it, has PostGIS for both.
    docker build -q -t "$PG_IMAGE" - <<'EOF'
FROM postgres:17
RUN apt-get update \
    && apt-get install -y --no-install-recommends postgresql-17-postgis-3 \
    && rm -rf /var/lib/apt/lists/*
EOF

    docker network create "$NETWORK" >/dev/null
    # The key must belong to postgres with mode 0600, so the files are copied
    # in rather than read from the mount.
    docker run -d --name pg --network "$NETWORK" \
        -e POSTGRES_HOST_AUTH_METHOD=trust \
        -v "$dir":/tls:ro "$PG_IMAGE" bash -c '
            install -o postgres -g postgres -m 600 \
                /tls/server.key /tls/server.crt /tls/pg_hba.conf /var/lib/postgresql/
            exec docker-entrypoint.sh postgres -c ssl=on \
                -c ssl_cert_file=/var/lib/postgresql/server.crt \
                -c ssl_key_file=/var/lib/postgresql/server.key \
                -c hba_file=/var/lib/postgresql/pg_hba.conf' >/dev/null

    # Over TCP: the entrypoint's initdb server listens on the socket only.
    local i
    for i in $(seq 1 60); do
        if docker exec pg pg_isready -q -h 127.0.0.1 -U postgres; then
            break
        fi
        if [ "$i" = 60 ]; then
            docker logs pg >&2
            die "PostgreSQL did not start"
        fi
        sleep 1
    done

    # validate wants the NOTIFY triggers: the function as sql/setup_notify.sql
    # defines it (its example trigger cut off), then one per table.
    {
        echo "CREATE EXTENSION postgis;"
        sed '/^-- Example: attach the trigger/,$d' "$ROOT/sql/setup_notify.sql"
        cat <<'EOF'

CREATE TABLE places (id int PRIMARY KEY, name text, kind text, geom geometry(Point, 4326));
INSERT INTO places
SELECT i, 'place ' || i, CASE WHEN i % 3 = 0 THEN 'city' ELSE 'town' END,
       ST_SetSRID(ST_MakePoint((i * 37) % 360 - 179.5, (i * 11) % 160 - 79.5), 4326)
FROM generate_series(1, 5000) AS i;
CREATE TABLE areas (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
INSERT INTO areas
SELECT id, name, ST_Buffer(geom, 1.5, 4)::geometry(Polygon, 4326)
FROM places WHERE id <= 500;
CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON places
    FOR EACH ROW EXECUTE FUNCTION notify_tile_update('places');
CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON areas
    FOR EACH ROW EXECUTE FUNCTION notify_tile_update('areas');
EOF
    } | docker exec -i pg psql -q -v ON_ERROR_STOP=1 -U postgres

    cat >config.toml <<'EOF'
[database]
host = "pg"
port = 5432
user = "postgres"
dbname = "postgres"
sslmode = "verify-full"
sslrootcert = "/smoke/ca.crt"

[[sources]]
name = "smoke"
mbtiles_path = "/tmp/tilefeed-smoke/smoke.mbtiles"
min_zoom = 0
max_zoom = 6
generation_backend = "memory"

[[sources.layers]]
name = "places"
table = "places"
geometry_column = "geom"
id_column = "id"
srid = 4326
properties = ["name", "kind"]

[[sources.layers]]
name = "areas"
table = "areas"
geometry_column = "geom"
id_column = "id"
srid = 4326
properties = ["name"]
EOF
    rm -f ca.key ca.srl server.csr server.ext
    echo "PostGIS with TLS is up as pg on the $NETWORK network"
}

run_smoke() {
    local file=$1 bin
    [ -f "$file" ] || die "no such file: $file"
    # shellcheck source=/dev/null
    . /etc/os-release
    echo "== $PRETTY_NAME ($(uname -m)), glibc $(getconf GNU_LIBC_VERSION | cut -d' ' -f2)"
    echo "== $(basename "$file")"

    case "$file" in
    *.deb)
        dpkg-deb -f "$file" Package Version Architecture Depends
        # Refuses the package when Depends isn't met (no apt: no repositories).
        dpkg -i "$file"
        bin=/usr/bin/tilefeed
        ;;
    *.rpm)
        rpm -qp --requires "$file" | grep -E '^(libc|libm|libgcc|ld-linux)' || true
        # Refuses the package when a Requires isn't met.
        rpm -i "$file"
        bin=/usr/bin/tilefeed
        ;;
    *)
        bin=$file
        ;;
    esac

    local out=/tmp/tilefeed-smoke
    rm -rf "$out"
    mkdir -p "$out"

    "$bin" --version
    "$bin" -c /smoke/config.toml validate
    "$bin" -c /smoke/config.toml generate
    "$bin" inspect "$out/smoke.mbtiles" | tee "$out/inspect.txt"
    grep -Eq '^Total tiles: [1-9]' "$out/inspect.txt" || die "generate wrote no tiles"
    "$bin" export "$out/smoke.mbtiles" "$out/smoke.pmtiles"
    [ -s "$out/smoke.pmtiles" ] || die "export wrote no PMTiles archive"
    "$bin" diff "$out/smoke.mbtiles" "$out/smoke.mbtiles"
    echo "== OK: $(basename "$file") on $PRETTY_NAME"
}

case "${1:-}" in
db)
    [ $# -eq 2 ] || die "usage: $0 db <dir>"
    start_db "$2"
    ;;
run)
    [ $# -eq 2 ] || die "usage: $0 run <file>"
    run_smoke "$2"
    ;;
*)
    die "usage: $0 db <dir> | run <file>"
    ;;
esac
