//! Geometry against a tile's rectangle: whether a geometry intersects it (in
//! world coordinates, for choosing a tile's features) and clipping lines and
//! rings to it (in tile units, with the buffer).
//!
//! A rectangle is `[min x, min y, max x, max y]`; edges count as inside, as
//! `ST_Intersects` counts a geometry touching a tile's edge.

use super::store::{GeomRec, Kind, Store};

pub(crate) type Rect = [f64; 4];

fn inside(p: [f64; 2], r: &Rect) -> bool {
    p[0] >= r[0] && p[0] <= r[2] && p[1] >= r[1] && p[1] <= r[3]
}

/// The part `t0..t1` (of 0..1) of segment `a`→`b` inside `r`, if any
/// (Liang–Barsky).
fn clip_segment(a: [f64; 2], b: [f64; 2], r: &Rect) -> Option<(f64, f64)> {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for (p, q) in [
        (-dx, a[0] - r[0]),
        (dx, r[2] - a[0]),
        (-dy, a[1] - r[1]),
        (dy, r[3] - a[1]),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                if t > t1 {
                    return None;
                }
                t0 = t0.max(t);
            } else {
                if t < t0 {
                    return None;
                }
                t1 = t1.min(t);
            }
        }
    }
    Some((t0, t1))
}

/// Whether `p` lies inside the polygon made of `rings` (even–odd, so holes
/// are holes).
fn point_in_rings<'a>(p: [f64; 2], rings: impl Iterator<Item = &'a [[f64; 2]]>) -> bool {
    let mut inside = false;
    for ring in rings {
        let n = ring.len();
        if n < 3 {
            continue;
        }
        let mut j = n - 1;
        for i in 0..n {
            let (a, b) = (ring[i], ring[j]);
            if (a[1] > p[1]) != (b[1] > p[1])
                && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0]
            {
                inside = !inside;
            }
            j = i;
        }
    }
    inside
}

/// Whether a line (or ring, read as a line) touches `r`.
fn path_hits(points: &[[f64; 2]], r: &Rect) -> bool {
    if points.iter().any(|p| inside(*p, r)) {
        return true;
    }
    points
        .windows(2)
        .any(|w| clip_segment(w[0], w[1], r).is_some())
}

/// Whether geometry `g` of `store` intersects `r` (world coordinates).
///
/// Straight edges are straight in Web Mercator here, as the tiles draw
/// them; PostGIS draws them straight in longitude and latitude, so a long
/// edge can cross a tile here and not there, or the other way round.
pub(crate) fn intersects(store: &Store, g: &GeomRec, r: &Rect) -> bool {
    let b = g.bbox;
    if b[2] < r[0] || b[0] > r[2] || b[3] < r[1] || b[1] > r[3] {
        return false;
    }
    if b[0] >= r[0] && b[2] <= r[2] && b[1] >= r[1] && b[3] <= r[3] {
        return true;
    }
    match g.kind {
        Kind::Point => (g.r0..g.r1).any(|i| store.ring(i).iter().any(|p| inside(*p, r))),
        Kind::Line => (g.r0..g.r1).any(|i| path_hits(store.ring(i), r)),
        Kind::Polygon => store.polygons(g).any(|rings| polygon_hits(store, rings, r)),
        // A collection where one of its members does.
        Kind::Unknown => store.members(g).any(|(rings, polygon)| {
            if polygon {
                polygon_hits(store, rings, r)
            } else {
                rings.into_iter().any(|i| path_hits(store.ring(i), r))
            }
        }),
    }
}

/// Whether the polygon of `rings` (shell first) intersects `r`.
fn polygon_hits(store: &Store, rings: std::ops::Range<u32>, r: &Rect) -> bool {
    if rings.clone().any(|i| path_hits(store.ring(i), r)) {
        return true;
    }
    // No edge crosses the rectangle: it is inside the polygon entirely, or
    // outside.
    let centre = [(r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0];
    point_in_rings(centre, rings.map(|i| store.ring(i)))
}

/// Bounding box of points.
pub(crate) fn bbox(points: &[[f64; 2]]) -> Rect {
    let mut b = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for p in points {
        b = [
            b[0].min(p[0]),
            b[1].min(p[1]),
            b[2].max(p[0]),
            b[3].max(p[1]),
        ];
    }
    b
}

fn within(b: &Rect, r: &Rect) -> bool {
    b[0] >= r[0] && b[2] <= r[2] && b[1] >= r[1] && b[3] <= r[3]
}

fn disjoint(b: &Rect, r: &Rect) -> bool {
    b[2] < r[0] || b[0] > r[2] || b[3] < r[1] || b[1] > r[3]
}

/// The pieces of a line inside `r`: a line leaving and re-entering the
/// rectangle becomes several.
pub(crate) fn clip_line(points: &[[f64; 2]], r: &Rect, out: &mut Vec<Vec<[f64; 2]>>) {
    let b = bbox(points);
    if within(&b, r) {
        out.push(points.to_vec());
        return;
    }
    if disjoint(&b, r) {
        return;
    }
    if points.len() == 1 {
        if inside(points[0], r) {
            out.push(points.to_vec());
        }
        return;
    }
    let lerp =
        |a: [f64; 2], c: [f64; 2], t: f64| [a[0] + (c[0] - a[0]) * t, a[1] + (c[1] - a[1]) * t];
    let mut current: Vec<[f64; 2]> = Vec::new();
    for w in points.windows(2) {
        match clip_segment(w[0], w[1], r) {
            Some((t0, t1)) => {
                if t0 > 0.0 && !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                if current.is_empty() {
                    current.push(if t0 > 0.0 { lerp(w[0], w[1], t0) } else { w[0] });
                }
                current.push(if t1 < 1.0 { lerp(w[0], w[1], t1) } else { w[1] });
                if t1 < 1.0 {
                    out.push(std::mem::take(&mut current));
                }
            }
            None => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
}

/// A ring (open: its last point is not its first again) clipped to `r`
/// (Sutherland–Hodgman). Empty when the ring lies outside; the rectangle
/// itself when the ring surrounds it.
pub(crate) fn clip_ring(points: &[[f64; 2]], r: &Rect) -> Vec<[f64; 2]> {
    let b = bbox(points);
    if within(&b, r) {
        return points.to_vec();
    }
    if disjoint(&b, r) {
        return Vec::new();
    }
    let mut ring = points.to_vec();
    // Each edge of the rectangle: which side of it is in, and where a
    // segment crosses it.
    for edge in 0..4 {
        if ring.is_empty() {
            break;
        }
        let keep = |p: [f64; 2]| match edge {
            0 => p[0] >= r[0],
            1 => p[0] <= r[2],
            2 => p[1] >= r[1],
            _ => p[1] <= r[3],
        };
        let cross = |a: [f64; 2], c: [f64; 2]| {
            let t = match edge {
                0 => (r[0] - a[0]) / (c[0] - a[0]),
                1 => (r[2] - a[0]) / (c[0] - a[0]),
                2 => (r[1] - a[1]) / (c[1] - a[1]),
                _ => (r[3] - a[1]) / (c[1] - a[1]),
            };
            let mut p = [a[0] + (c[0] - a[0]) * t, a[1] + (c[1] - a[1]) * t];
            // Exactly on the edge, whatever rounding made of it.
            match edge {
                0 => p[0] = r[0],
                1 => p[0] = r[2],
                2 => p[1] = r[1],
                _ => p[1] = r[3],
            }
            p
        };
        let mut out = Vec::with_capacity(ring.len() + 4);
        let mut prev = *ring.last().expect("non-empty");
        for &p in &ring {
            match (keep(prev), keep(p)) {
                (true, true) => out.push(p),
                (true, false) => out.push(cross(prev, p)),
                (false, true) => {
                    out.push(cross(prev, p));
                    out.push(p);
                }
                (false, false) => {}
            }
            prev = p;
        }
        ring = out;
    }
    ring
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::wkb;

    const R: Rect = [0.0, 0.0, 10.0, 10.0];

    #[test]
    fn segments_inside_crossing_and_missing() {
        assert_eq!(clip_segment([1.0, 1.0], [2.0, 2.0], &R), Some((0.0, 1.0)));
        let (t0, t1) = clip_segment([-5.0, 5.0], [15.0, 5.0], &R).unwrap();
        assert!((t0 - 0.25).abs() < 1e-12 && (t1 - 0.75).abs() < 1e-12);
        assert_eq!(clip_segment([-5.0, -5.0], [-1.0, 20.0], &R), None);
        // Touching a corner counts
        assert!(clip_segment([-1.0, 1.0], [1.0, -1.0], &R).is_some());
    }

    #[test]
    fn lines_split_where_they_leave() {
        let mut out = Vec::new();
        // In, out over the top, back in
        clip_line(&[[1.0, 1.0], [5.0, 15.0], [9.0, 1.0]], &R, &mut out);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0][0], [1.0, 1.0]);
        assert_eq!(out[0][1][1], 10.0);
        assert_eq!(out[1][1], [9.0, 1.0]);
        out.clear();
        clip_line(&[[20.0, 20.0], [30.0, 30.0]], &R, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn rings_clip_to_the_rectangle() {
        // A square overlapping the right edge
        let ring = [[5.0, 2.0], [15.0, 2.0], [15.0, 8.0], [5.0, 8.0]];
        let clipped = clip_ring(&ring, &R);
        let b = bbox(&clipped);
        assert_eq!(b, [5.0, 2.0, 10.0, 8.0]);
        // Surrounding the rectangle: the rectangle
        let big = [[-5.0, -5.0], [15.0, -5.0], [15.0, 15.0], [-5.0, 15.0]];
        assert_eq!(bbox(&clip_ring(&big, &R)), R);
        // Outside
        assert!(clip_ring(&[[20.0, 20.0], [30.0, 20.0], [30.0, 30.0]], &R).is_empty());
    }

    #[test]
    fn polygons_intersect_when_they_cover_or_cross_the_tile() {
        let mut store = Store::new();
        // In world coordinates via lon/lat: a big square around a tile
        // centre, one with a hole around it, and one beside it.
        let sq = |d: f64| -> Vec<(f64, f64)> { vec![(-d, -d), (d, -d), (d, d), (-d, d), (-d, -d)] };
        let outer = sq(40.0);
        let hole = sq(20.0);
        let around = wkb::read(&mut store, &wkb::tests::polygon(&[&outer]))
            .unwrap()
            .unwrap();
        let holed = wkb::read(&mut store, &wkb::tests::polygon(&[&outer, &hole]))
            .unwrap()
            .unwrap();
        let (cx, cy) = crate::tiles::lonlat_to_world(0.0, 0.0);
        let small: Rect = [cx - 0.001, cy - 0.001, cx + 0.001, cy + 0.001];
        assert!(intersects(&store, &store.geom(around), &small));
        // Inside the hole: no
        assert!(!intersects(&store, &store.geom(holed), &small));
        // A rectangle crossing the hole's edge: yes
        let (ex, _) = crate::tiles::lonlat_to_world(20.0, 0.0);
        let edge: Rect = [ex - 0.001, cy - 0.001, ex + 0.001, cy + 0.001];
        assert!(intersects(&store, &store.geom(holed), &edge));
        let line = wkb::read(
            &mut store,
            &wkb::tests::linestring(&[(50.0, -10.0), (50.0, 10.0)]),
        )
        .unwrap()
        .unwrap();
        assert!(!intersects(&store, &store.geom(line), &small));
        let (lx, _) = crate::tiles::lonlat_to_world(50.0, 0.0);
        let crossing: Rect = [lx - 0.001, cy - 0.001, lx + 0.001, cy + 0.001];
        assert!(intersects(&store, &store.geom(line), &crossing));
    }

    #[test]
    fn collections_intersect_where_a_member_does() {
        use wkb::tests::{linestring, multi, point, polygon};
        let mut store = Store::new();
        let sq = |x: f64, y: f64| -> Vec<(f64, f64)> {
            vec![
                (x, y),
                (x + 1.0, y),
                (x + 1.0, y + 1.0),
                (x, y + 1.0),
                (x, y),
            ]
        };
        let (west, east) = (sq(-30.0, 0.0), sq(30.0, 0.0));
        // Two polygons far apart, a line and a point between, a nested
        // collection holding a multi-polygon (-50..-30) with a hole
        // (-45..-35).
        let big = sq(-50.0, -50.0)
            .into_iter()
            .map(|(x, y)| (x + (x + 50.0) * 19.0, y + (y + 50.0) * 19.0))
            .collect::<Vec<_>>();
        let hole = sq(-45.0, -45.0)
            .into_iter()
            .map(|(x, y)| (x + (x + 45.0) * 9.0, y + (y + 45.0) * 9.0))
            .collect::<Vec<_>>();
        let gc = multi(
            7,
            &[
                polygon(&[&west]),
                linestring(&[(0.0, 20.0), (0.0, 22.0)]),
                polygon(&[&east]),
                point(10.0, -10.0),
                multi(7, &[multi(6, &[polygon(&[&big, &hole])])]),
            ],
        );
        let id = wkb::read(&mut store, &gc).unwrap().unwrap();
        let g = store.geom(id);
        assert_eq!(g.kind, Kind::Unknown);
        let kinds: Vec<bool> = store.members(&g).map(|(_, polygon)| polygon).collect();
        assert_eq!(kinds, [true, false, true, false, true]);
        let at = |lon: f64, lat: f64| -> Rect {
            let (x, y) = crate::tiles::lonlat_to_world(lon, lat);
            [x - 1e-4, y - 1e-4, x + 1e-4, y + 1e-4]
        };
        for (lon, lat, hit) in [
            (-29.5, 0.5, true),    // in the west polygon
            (30.5, 0.5, true),     // in the east one
            (0.0, 0.5, false),     // between them, inside the box
            (0.0, 21.0, true),     // on the line
            (1.0, 21.0, false),    // beside it
            (10.0, -10.0, true),   // on the point
            (-48.0, -48.0, true),  // in the nested polygon
            (-40.0, -40.0, false), // in its hole
        ] {
            assert_eq!(intersects(&store, &g, &at(lon, lat)), hit, "{lon} {lat}");
        }
        // Too deep: refused.
        let mut deep = point(0.0, 0.0);
        for _ in 0..40 {
            deep = multi(7, &[deep]);
        }
        assert!(wkb::read(&mut store, &deep).is_err());
    }
}
