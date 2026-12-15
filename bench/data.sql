-- Deterministic benchmark data: clustered points and small parcels around
-- 40 "towns" in a 14 x 12 degree area. Sizes scale with :scale (1 = 200k
-- points, 50k parcels).
\set ON_ERROR_STOP on
DROP SCHEMA IF EXISTS bench CASCADE;
CREATE SCHEMA bench;
SET search_path = bench, public;
SELECT setseed(0.42);

CREATE TABLE towns AS
SELECT i AS id, 62 + random() * 14 AS lon, 24 + random() * 12 AS lat, 0.02 + random() * 0.25 AS spread
FROM generate_series(1, 40) i;

-- Box-Muller around a random town, so density varies like real data.
CREATE TABLE points_4326 (id bigint PRIMARY KEY, name text, kind text, geom geometry(Point, 4326));
INSERT INTO points_4326
SELECT g, 'poi ' || g, (ARRAY['shop','school','clinic','mosque','bank'])[1 + (g % 5)],
       ST_SetSRID(ST_MakePoint(t.lon + t.spread * sqrt(-2 * ln(r1)) * cos(2 * pi() * r2),
                               t.lat + t.spread * sqrt(-2 * ln(r1)) * sin(2 * pi() * r2)), 4326)
FROM (SELECT g, 1 + floor(random() * 40)::int AS town, greatest(random(), 1e-9) AS r1, random() AS r2
      FROM generate_series(1, (200000 * :scale)::int) g) s
JOIN towns t ON t.id = s.town;

CREATE TABLE parcels_4326 (id bigint PRIMARY KEY, owner text, area_class int, geom geometry(Polygon, 4326));
INSERT INTO parcels_4326
SELECT g, 'owner ' || (g % 997), g % 7,
       ST_SetSRID(ST_MakeEnvelope(x, y, x + 0.0004 + random() * 0.0012, y + 0.0004 + random() * 0.0012), 4326)
FROM (SELECT g, t.lon + t.spread * sqrt(-2 * ln(r1)) * cos(2 * pi() * r2) AS x,
                t.lat + t.spread * sqrt(-2 * ln(r1)) * sin(2 * pi() * r2) AS y
      FROM (SELECT g, 1 + floor(random() * 40)::int AS town, greatest(random(), 1e-9) AS r1, random() AS r2
            FROM generate_series(1, (50000 * :scale)::int) g) s
      JOIN towns t ON t.id = s.town) p;

CREATE TABLE parcels_3857 (id bigint PRIMARY KEY, owner text, area_class int, geom geometry(Polygon, 3857));
INSERT INTO parcels_3857 SELECT id, owner, area_class, ST_Transform(geom, 3857) FROM parcels_4326;

CREATE INDEX ON points_4326 USING gist (geom);
CREATE INDEX ON parcels_4326 USING gist (geom);
CREATE INDEX ON parcels_3857 USING gist (geom);
ANALYZE;
SELECT 'points', count(*) FROM points_4326 UNION ALL SELECT 'parcels', count(*) FROM parcels_4326;
