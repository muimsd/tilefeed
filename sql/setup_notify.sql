-- Run this SQL in your PostGIS database to enable LISTEN/NOTIFY for tile updates.
-- Adjust the table name and columns to match your schema.

-- Generic trigger function that sends notifications on INSERT/UPDATE/DELETE.
--
-- Arguments: the layer name (must match `name` in config.toml) and,
-- optionally, the SRID of geometries stored without one (SRID 0, as
-- OGR_FDW and shp2pgsql without -s leave them); pass the layer's `srid`,
-- or '' for none. A third argument names the NOTIFY channel, matching
-- `[updates] channel` (default tile_update): give each tilefeed instance
-- that shares a database its own.
-- Without it, an SRID-0 row's old position is unknown: the notification
-- carries no old_bounds, so tiles at a moved or deleted feature's old place
-- are not cleared, but the write itself still succeeds.
--
-- The row's `id` may be of any type. A smallint, integer or bigint id, or a
-- domain over one (at any depth), is sent as a JSON number, as it always
-- was; any other (uuid, text, numeric, ...) as a JSON string, which
-- tilefeed casts back to the column's type to find the row. The string is
-- the same in every session: the id's text, except that a date or a
-- timestamp is written in ISO 8601 as JSON writes it (2024-02-03,
-- 2024-02-03T04:05:06.5), whatever the DateStyle, and a timestamptz at UTC
-- without an offset, whatever the TimeZone. Tables whose id isn't an
-- integer need this version of the function: an older one stored the id
-- in a BIGINT and failed the write. (`tilefeed validate` reports such a
-- trigger.)
CREATE OR REPLACE FUNCTION notify_tile_update()
RETURNS trigger AS $$
DECLARE
    payload TEXT;
    layer_name TEXT;
    feature_id JSONB;
    id_type regtype;
    id_json JSONB;
    id_text TEXT;
    is_domain boolean;
    base_oid oid;
    old_geom geometry;
    old_box geometry;
BEGIN
    -- The layer name is passed via TG_ARGV[0]
    layer_name := TG_ARGV[0];

    IF TG_OP = 'DELETE' THEN
        id_type := pg_typeof(OLD.id);
        id_json := to_jsonb(OLD.id);
        id_text := OLD.id::text;
    ELSE
        id_type := pg_typeof(NEW.id);
        id_json := to_jsonb(NEW.id);
        id_text := NEW.id::text;
    END IF;
    -- A domain's base type, through domains over domains (the common
    -- types need no lookup).
    IF id_type NOT IN ('smallint'::regtype, 'integer'::regtype, 'bigint'::regtype,
                       'uuid'::regtype, 'text'::regtype, 'character varying'::regtype,
                       'numeric'::regtype, 'date'::regtype,
                       'timestamp without time zone'::regtype,
                       'timestamp with time zone'::regtype) THEN
        LOOP
            SELECT t.typtype = 'd', t.typbasetype INTO is_domain, base_oid
            FROM pg_catalog.pg_type t WHERE t.oid = id_type;
            EXIT WHEN is_domain IS NOT TRUE;
            id_type := base_oid;
        END LOOP;
    END IF;
    feature_id := CASE
        WHEN id_type IN ('smallint'::regtype, 'integer'::regtype, 'bigint'::regtype,
                         'date'::regtype, 'timestamp without time zone'::regtype)
            THEN id_json
        WHEN id_type = 'timestamp with time zone'::regtype
            THEN to_jsonb((id_json #>> '{}')::timestamptz AT TIME ZONE 'UTC')
        ELSE to_jsonb(id_text) END;

    IF TG_OP = 'INSERT' THEN
        payload := json_build_object(
            'layer', layer_name,
            'id', feature_id,
            'op', 'insert'
        )::TEXT;
    ELSE
        -- UPDATE and DELETE include the old bounds, so tiles at the old
        -- location are refreshed (or cleared) too
        old_geom := OLD.geom;
        IF old_geom IS NOT NULL AND ST_SRID(old_geom) = 0 THEN
            IF TG_NARGS > 1 AND TG_ARGV[1] <> '' THEN
                old_geom := ST_SetSRID(old_geom, TG_ARGV[1]::int);
            ELSE
                old_geom := NULL;
            END IF;
        END IF;
        old_box := ST_Envelope(ST_Transform(old_geom, 4326));

        payload := json_build_object(
            'layer', layer_name,
            'id', feature_id,
            'op', lower(TG_OP),
            'old_bounds', json_build_object(
                'min_lon', ST_XMin(old_box),
                'min_lat', ST_YMin(old_box),
                'max_lon', ST_XMax(old_box),
                'max_lat', ST_YMax(old_box)
            )
        )::TEXT;
    END IF;

    PERFORM pg_notify(CASE WHEN TG_NARGS > 2 AND TG_ARGV[2] <> '' THEN TG_ARGV[2] ELSE 'tile_update' END, payload);

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

-- Example: attach the trigger to a 'buildings' table
-- Change 'buildings' to your actual table name
-- The argument 'buildings' must match the layer name in config.toml
DROP TRIGGER IF EXISTS tile_update_trigger ON buildings;
CREATE TRIGGER tile_update_trigger
    AFTER INSERT OR UPDATE OR DELETE ON buildings
    FOR EACH ROW
    EXECUTE FUNCTION notify_tile_update('buildings');

-- A table whose geometries have no SRID (0) passes the SRID as a second
-- argument, matching the layer's `srid`:
--     EXECUTE FUNCTION notify_tile_update('parcels', '2263');

-- A tilefeed instance with `[updates] channel = "tiles_city_a"`:
--     EXECUTE FUNCTION notify_tile_update('parcels', '', 'tiles_city_a');

-- To add more tables, just create additional triggers:
-- DROP TRIGGER IF EXISTS tile_update_trigger ON roads;
-- CREATE TRIGGER tile_update_trigger
--     AFTER INSERT OR UPDATE OR DELETE ON roads
--     FOR EACH ROW
--     EXECUTE FUNCTION notify_tile_update('roads');
