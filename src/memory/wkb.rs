//! Reading the WKB `ST_AsBinary` sends, straight into a [`Store`].
//!
//! ISO WKB (what `ST_AsBinary` writes, `1001` for a 3D point) and EWKB flags
//! (`0x80000000` Z, `0x40000000` M, `0x20000000` SRID) are both understood;
//! Z and M are dropped. Curves and other types the MVT encoder can't draw
//! are rejected as unsupported, leaving the row without a geometry.

use anyhow::{bail, Result};

use super::store::{Kind, Store};

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.at + n > self.data.len() {
            bail!("WKB ends early");
        }
        let out = &self.data[self.at..self.at + n];
        self.at += n;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self, le: bool) -> Result<u32> {
        let b: [u8; 4] = self.bytes(4)?.try_into().expect("4 bytes");
        Ok(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    fn f64(&mut self, le: bool) -> Result<f64> {
        let b: [u8; 8] = self.bytes(8)?.try_into().expect("8 bytes");
        Ok(if le {
            f64::from_le_bytes(b)
        } else {
            f64::from_be_bytes(b)
        })
    }
}

/// A geometry's header: byte order, base type (1–7) and how many ordinates
/// each position has.
struct Header {
    le: bool,
    base: u32,
    dims: usize,
}

fn header(r: &mut Reader) -> Result<Header> {
    let le = match r.u8()? {
        0 => false,
        1 => true,
        other => bail!("bad WKB byte order {other}"),
    };
    let raw = r.u32(le)?;
    let (mut z, mut m) = (raw & 0x8000_0000 != 0, raw & 0x4000_0000 != 0);
    if raw & 0x2000_0000 != 0 {
        r.u32(le)?; // EWKB SRID
    }
    let code = raw & 0x0fff_ffff;
    let base = code % 1000;
    match code / 1000 {
        0 => {}
        1 => z = true,
        2 => m = true,
        3 => (z, m) = (true, true),
        _ => bail!("unsupported WKB type {code}"),
    }
    Ok(Header {
        le,
        base,
        dims: 2 + usize::from(z) + usize::from(m),
    })
}

/// A position, or `None` for the NaN coordinates of an empty point.
fn position(r: &mut Reader, h: &Header) -> Result<Option<(f64, f64)>> {
    let x = r.f64(h.le)?;
    let y = r.f64(h.le)?;
    for _ in 2..h.dims {
        r.f64(h.le)?;
    }
    Ok((x.is_finite() && y.is_finite()).then_some((x, y)))
}

/// Read `wkb` into `store`. `Ok(None)` for an empty geometry; an error for
/// a malformed or unsupported one.
pub(crate) fn read(store: &mut Store, wkb: &[u8]) -> Result<Option<u32>> {
    let mut r = Reader { data: wkb, at: 0 };
    let mut b = store.builder();
    let h = header(&mut r)?;
    let kind = match h.base {
        1 => {
            b.begin_ring(1);
            if let Some((x, y)) = position(&mut r, &h)? {
                b.push(x, y);
            }
            b.end_ring();
            Kind::Point
        }
        2 => {
            line(&mut r, &h, &mut b)?;
            Kind::Line
        }
        3 => {
            polygon(&mut r, &h, &mut b)?;
            Kind::Polygon
        }
        4..=6 => {
            let n = r.u32(h.le)? as usize;
            if h.base == 4 {
                b.begin_ring(n);
            }
            for _ in 0..n {
                let part = header(&mut r)?;
                match (h.base, part.base) {
                    (4, 1) => {
                        if let Some((x, y)) = position(&mut r, &part)? {
                            b.push(x, y);
                        }
                    }
                    (5, 2) => line(&mut r, &part, &mut b)?,
                    (6, 3) => polygon(&mut r, &part, &mut b)?,
                    (outer, inner) => bail!("WKB type {outer} holding type {inner}"),
                }
            }
            if h.base == 4 {
                b.end_ring();
            }
            match h.base {
                4 => Kind::Point,
                5 => Kind::Line,
                _ => Kind::Polygon,
            }
        }
        7 => {
            collection(&mut r, &h, &mut b)?;
            Kind::Unknown
        }
        other => bail!("unsupported WKB geometry type {other}"),
    };
    Ok(b.finish(kind))
}

fn line(r: &mut Reader, h: &Header, b: &mut super::store::GeomBuilder) -> Result<()> {
    let n = r.u32(h.le)? as usize;
    b.begin_ring(n);
    for _ in 0..n {
        if let Some((x, y)) = position(r, h)? {
            b.push(x, y);
        }
    }
    b.end_ring();
    Ok(())
}

fn polygon(r: &mut Reader, h: &Header, b: &mut super::store::GeomBuilder) -> Result<()> {
    let rings = r.u32(h.le)?;
    for _ in 0..rings {
        line(r, h, b)?;
    }
    b.end_polygon();
    Ok(())
}

/// A collection's members, flattened: they only give it a bounding box.
fn collection(r: &mut Reader, h: &Header, b: &mut super::store::GeomBuilder) -> Result<()> {
    let n = r.u32(h.le)?;
    for _ in 0..n {
        let part = header(r)?;
        match part.base {
            1 => {
                b.begin_ring(1);
                if let Some((x, y)) = position(r, &part)? {
                    b.push(x, y);
                }
                b.end_ring();
            }
            2 => line(r, &part, b)?,
            3 => polygon(r, &part, b)?,
            4..=7 => {
                let m = r.u32(part.le)?;
                for _ in 0..m {
                    let inner = header(r)?;
                    match inner.base {
                        1 => {
                            b.begin_ring(1);
                            if let Some((x, y)) = position(r, &inner)? {
                                b.push(x, y);
                            }
                            b.end_ring();
                        }
                        2 => line(r, &inner, b)?,
                        3 => polygon(r, &inner, b)?,
                        other => bail!("unsupported WKB type {other} in a collection"),
                    }
                }
            }
            other => bail!("unsupported WKB type {other} in a collection"),
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Little-endian ISO WKB writers, for tests.
    pub fn point(x: f64, y: f64) -> Vec<u8> {
        let mut v = vec![1];
        v.extend(1u32.to_le_bytes());
        v.extend(x.to_le_bytes());
        v.extend(y.to_le_bytes());
        v
    }

    fn ring_bytes(v: &mut Vec<u8>, ring: &[(f64, f64)]) {
        v.extend((ring.len() as u32).to_le_bytes());
        for (x, y) in ring {
            v.extend(x.to_le_bytes());
            v.extend(y.to_le_bytes());
        }
    }

    pub fn linestring(points: &[(f64, f64)]) -> Vec<u8> {
        let mut v = vec![1];
        v.extend(2u32.to_le_bytes());
        ring_bytes(&mut v, points);
        v
    }

    pub fn polygon(rings: &[&[(f64, f64)]]) -> Vec<u8> {
        let mut v = vec![1];
        v.extend(3u32.to_le_bytes());
        v.extend((rings.len() as u32).to_le_bytes());
        for ring in rings {
            ring_bytes(&mut v, ring);
        }
        v
    }

    pub fn multi(base: u32, parts: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![1];
        v.extend(base.to_le_bytes());
        v.extend((parts.len() as u32).to_le_bytes());
        for p in parts {
            v.extend(p);
        }
        v
    }

    #[test]
    fn reads_every_simple_type() {
        let mut store = Store::new();
        let p = read(&mut store, &point(2.0, 48.0)).unwrap().unwrap();
        assert_eq!(store.geom(p).kind, Kind::Point);
        let l = read(&mut store, &linestring(&[(0.0, 0.0), (1.0, 1.0)]))
            .unwrap()
            .unwrap();
        assert_eq!(store.ring(store.geom(l).r0).len(), 2);
        let sq: &[(f64, f64)] = &[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)];
        let mp = multi(6, &[polygon(&[sq, sq]), polygon(&[sq])]);
        let id = read(&mut store, &mp).unwrap().unwrap();
        let g = store.geom(id);
        assert_eq!(g.kind, Kind::Polygon);
        assert_eq!(store.polygons(&g).count(), 2);
        let pts = multi(4, &[point(1.0, 1.0), point(2.0, 2.0), point(3.0, 3.0)]);
        let id = read(&mut store, &pts).unwrap().unwrap();
        let g = store.geom(id);
        assert_eq!(store.ring(g.r0).len(), 3);
        // Projected: x of lon 0 is the middle of the world
        assert_eq!(store.ring(store.geom(l).r0)[0][0], 0.5);
    }

    #[test]
    fn empty_and_3d_and_big_endian() {
        let mut store = Store::new();
        assert!(read(&mut store, &point(f64::NAN, f64::NAN))
            .unwrap()
            .is_none());
        // ISO 3D point (1001), big-endian
        let mut v = vec![0];
        v.extend(1001u32.to_be_bytes());
        for c in [10.0f64, 20.0, 30.0] {
            v.extend(c.to_be_bytes());
        }
        let g = read(&mut store, &v).unwrap().unwrap();
        let (x, _) = crate::tiles::lonlat_to_world(10.0, 20.0);
        assert_eq!(store.ring(store.geom(g).r0)[0][0], x);
        // EWKB with an SRID and Z
        let mut v = vec![1];
        v.extend((1u32 | 0x8000_0000 | 0x2000_0000).to_le_bytes());
        v.extend(4326u32.to_le_bytes());
        for c in [10.0f64, 20.0, 30.0] {
            v.extend(c.to_le_bytes());
        }
        assert!(read(&mut store, &v).unwrap().is_some());
        // Truncated, or a curve
        assert!(read(&mut store, &point(1.0, 2.0)[..10]).is_err());
        let mut curve = vec![1];
        curve.extend(8u32.to_le_bytes());
        assert!(read(&mut store, &curve).is_err());
    }
}
